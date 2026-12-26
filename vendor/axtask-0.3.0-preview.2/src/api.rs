//! Task APIs for multi-task configuration.

use alloc::{
    string::String,
    sync::{Arc, Weak},
};

use kernel_guard::NoPreemptIrqSave;

pub use crate::run_queue::handoff_pipe_reader;
pub(crate) use crate::run_queue::{current_run_queue, select_run_queue};
#[doc(cfg(all(feature = "multitask", feature = "task-ext")))]
#[cfg(feature = "task-ext")]
pub use crate::task::{AxTaskExt, TaskExt};
#[doc(cfg(all(feature = "multitask", feature = "irq")))]
#[cfg(feature = "irq")]
pub use crate::timers::{register_timer_callback, register_timer_irq_callback};
#[doc(cfg(feature = "multitask"))]
pub use crate::{
    task::{CurrentTask, PreparedTask, SCHED_FIFO, SCHED_OTHER, SCHED_RR, TaskId, TaskInner, TaskState},
    wait_queue::WaitQueue,
};

/// The reference type of a task.
pub type AxTaskRef = Arc<AxTask>;

/// The weak reference type of a task.
pub type WeakAxTaskRef = Weak<AxTask>;

/// The wrapper type for [`cpumask::CpuMask`] with SMP configuration.
pub type AxCpuMask = cpumask::CpuMask<{ axconfig::plat::MAX_CPU_NUM }>;

cfg_if::cfg_if! {
    if #[cfg(feature = "sched-rr")] {
        const MAX_TIME_SLICE: usize = 20;
        pub(crate) type AxTask = axsched::RRTask<TaskInner, MAX_TIME_SLICE>;
        pub(crate) type Scheduler = axsched::RRScheduler<TaskInner, MAX_TIME_SLICE>;
    } else if #[cfg(feature = "sched-cfs")] {
        pub(crate) type AxTask = axsched::CFSTask<TaskInner>;
        pub(crate) type Scheduler = axsched::CFScheduler<TaskInner>;
    } else {
        // If no scheduler features are set, use FIFO as the default.
        pub(crate) type AxTask = axsched::FifoTask<TaskInner>;
        pub(crate) type Scheduler = axsched::FifoScheduler<TaskInner>;
    }
}

#[cfg(feature = "preempt")]
struct KernelGuardIfImpl;

#[cfg(feature = "preempt")]
#[crate_interface::impl_interface]
impl kernel_guard::KernelGuardIf for KernelGuardIfImpl {
    fn disable_preempt() {
        if let Some(curr) = current_may_uninit() {
            curr.disable_preempt();
        }
    }

    fn enable_preempt() {
        if let Some(curr) = current_may_uninit() {
            curr.enable_preempt(true);
        }
    }
}

/// Update the running task's saved context during an address-space switch.
///
/// # Safety
/// The caller must also switch the active hardware context before releasing
/// the guard. The callback must not yield, schedule or access the saved
/// context through another reference.
pub unsafe fn update_current_context(
    _guard: &NoPreemptIrqSave,
    update: impl FnOnce(&mut axhal::context::TaskContext),
) {
    // SAFETY: the current task is pinned and its scheduler is excluded.
    update(unsafe { &mut *current().ctx_mut_ptr() });
}

/// Gets the current task, or returns [`None`] if the current task is not
/// initialized.
pub fn current_may_uninit() -> Option<CurrentTask> {
    CurrentTask::try_get()
}

/// Gets the current task.
///
/// # Panics
///
/// Panics if the current task is not initialized.
pub fn current() -> CurrentTask {
    CurrentTask::get()
}

/// Initializes the task scheduler (for the primary CPU).
pub fn init_scheduler() {
    info!("Initialize scheduling...");

    // Initialize the run queue.
    crate::run_queue::init();

    info!("  use {} scheduler.", Scheduler::scheduler_name());
}

pub(crate) fn cpu_mask_full() -> AxCpuMask {
    use spin::Lazy;

    static CPU_MASK_FULL: Lazy<AxCpuMask> = Lazy::new(|| {
        let cpu_num = axhal::cpu_num();
        let mut cpumask = AxCpuMask::new();
        for cpu_id in 0..cpu_num {
            cpumask.set(cpu_id, true);
        }
        cpumask
    });

    *CPU_MASK_FULL
}

/// Initializes the task scheduler for secondary CPUs.
pub fn init_scheduler_secondary() {
    crate::run_queue::init_secondary();
}

/// End an ordinary RR task's turn after the last guard is released.
/// Do not block for I/O or disturb the priority of a real-time task.
#[inline]
pub fn defer_voluntary_yield() {
    #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    {
        let mut rq = current_run_queue::<NoPreemptIrqSave>();
        let curr = current();
        if !curr.is_realtime() && !curr.is_idle() && rq.has_ready_tasks() {
            curr.expire_time_slice();
            curr.set_preempt_pending(true);
        }
    }
}

/// Whether an interrupt requested a switch inside a non-preemptible region.
#[inline]
pub fn preempt_pending() -> bool {
    #[cfg(feature = "preempt")]
    return current_may_uninit().is_some_and(|task| task.is_need_resched());
    #[cfg(not(feature = "preempt"))]
    false
}

/// Checks whether the current task should be preempted without modifying
/// the preempt disable counter when no reschedule is pending.
#[inline]
pub fn check_preempt_pending() {
    #[cfg(feature = "preempt")]
    if let Some(curr) = current_may_uninit()
        && curr.can_preempt(0)
        && curr.is_need_resched()
    {
        TaskInner::current_check_preempt_pending();
    }
}

/// Atomically runs `prepare(&curr, &mut *lock)` under the current run queue lock
/// and parks the current task if `prepare` returns `true`. Returns `false` if
/// `prepare` returned `false` or an interrupt prevented parking.
pub fn park_with<T>(
    lock: &kspin::SpinNoIrq<T>,
    prepare: impl FnOnce(&AxTaskRef, &mut T) -> bool,
) -> bool {
    let curr = current();
    let parked = {
        let mut rq = current_run_queue::<NoPreemptIrqSave>();
        let mut guard = lock.lock();
        curr.set_direct_parked(true);
        if !prepare(&curr, &mut guard) {
            curr.set_direct_parked(false);
            return false;
        }
        // Only the blocking path needs a strong reference across switch_to.
        let _task_pin = curr.clone();
        let parked = rq.blocked_resched_guard(guard);
        curr.set_direct_parked(false);
        parked
    };
    crate::run_queue::reap_exited_tasks();
    parked
}

/// True when IRQ and preemption exclusion serialize access across the whole system.
pub const SINGLE_CPU: bool = !cfg!(feature = "smp");

/// User waits require a local run queue and an architecture return anchor.
pub const USER_WAIT_SUPPORTED: bool = SINGLE_CPU
    && cfg!(any(target_arch = "riscv64", target_arch = "loongarch64"));

/// An owned operation between waiter publication and user-return completion.
/// The sole owner is the task's user loop. No run-queue borrow, fd borrow or
/// pipe lock survives the return from the syscall handler.
#[must_use]
pub struct UserWait<T> {
    value: T,
    pin: AxTaskRef,
    guard: NoPreemptIrqSave,
    resume_irq_off: bool,
    local: core::marker::PhantomData<*mut ()>,
}

impl<T> UserWait<T> {
    /// Transfer the *same* guard used to register this task as a waiter.
    #[inline]
    pub fn new(value: T, guard: NoPreemptIrqSave) -> Self {
        assert!(USER_WAIT_SUPPORTED);
        Self { value, pin: current().clone(), guard, resume_irq_off: false, local: core::marker::PhantomData }
    }

    /// Enroll directly from the UP user loop. The guard already covers
    /// lookup, mailbox registration and (on success) the next user entry.
    #[inline]
    pub fn new_irq_off(value: T, guard: NoPreemptIrqSave) -> Self {
        Self { resume_irq_off: true, ..Self::new(value, guard) }
    }

    /// Attach syscall accounting without releasing the enrollment guard.
    #[inline]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> UserWait<U> {
        UserWait { value: f(self.value), pin: self.pin, guard: self.guard, resume_irq_off: self.resume_irq_off, local: self.local }
    }

    #[cfg(all(not(feature = "smp"), any(target_arch = "riscv64", target_arch = "loongarch64")))]
    #[inline]
    fn finish(self) -> (T, Option<NoPreemptIrqSave>) {
        debug_assert!(current().ptr_eq(&self.pin));
        self.pin.end_local_wait();
        drop(self.pin);
        if self.resume_irq_off && !crate::run_queue::has_exited_tasks() {
            return (self.value, Some(self.guard));
        }
        drop(self.guard);
        crate::run_queue::reap_exited_tasks();
        (self.value, None)
    }
}

/// Runs a user task until exit. Each invocation begins on initial entry or
/// at the unique completion point of a previously suspended syscall.
#[inline]
pub fn run_user_loop<T>(
    mut enter: impl FnMut(Option<(T, Option<NoPreemptIrqSave>)>) -> Option<UserWait<T>>,
) {
    #[cfg(any(feature = "smp", not(any(target_arch = "riscv64", target_arch = "loongarch64"))))]
    assert!(enter(None).is_none());

    #[cfg(all(not(feature = "smp"), any(target_arch = "riscv64", target_arch = "loongarch64")))]
    {
        use axhal::context::TaskContext;
        type Next = *const TaskContext;
        #[unsafe(link_section = ".text.switch.user.turn")]
        unsafe extern "C" fn turn<F: FnMut(usize, usize) -> Next>(
            data: *mut (), sp: usize, resume: usize,
        ) -> Next {
            // SAFETY: the driver invokes this callback synchronously, once
            // per turn. No reference into the frame crosses the ABI return.
            unsafe { (&mut *data.cast::<F>())(sp, resume) }
        }
        #[inline]
        fn drive<F: FnMut(usize, usize) -> Next>(mut f: F) {
            // SAFETY: f lives in the caller above the fixed stack anchor.
            // The driver cannot return until the last turn signals exit.
            unsafe { TaskContext::drive_user((&raw mut f).cast(), turn::<F>) }
        }

        let mut pending: Option<UserWait<T>> = None;
        drive(move |sp, resume| loop {
            let completed = pending.take().map(UserWait::finish);
            let Some(wait) = enter(completed) else {
                return core::ptr::null();
            };
            // The handler has returned. Publish all owned state in the
            // persistent frame *before* committing the transition to Blocked.
            pending = Some(wait);
            // SAFETY: the live ticket pins current and holds IRQ exclusion.
            // sp/resume were supplied by drive_user on this very stack.
            if let Some(next) = unsafe { crate::run_queue::park_user(sp, resume) } {
                return next;
            }
            // Interrupt won enrollment. Complete/cancel under the same rules
            // as an ordinary wake, without performing a context switch.
        });
    }
}

/// Unblocks a blocked task and places it back into its run queue.
pub fn unblock_task(task: &AxTaskRef) {
    unblock_owned_task(task.clone());
}

/// Transfers a wait queue's task reference directly to the scheduler.
pub fn unblock_owned_task(task: AxTaskRef) {
    let mut rq = select_run_queue::<NoPreemptIrqSave>(&task);
    rq.unblock_task(task, false);
}

/// Wake the reader after a successful short-pipe payload handoff.
#[unsafe(link_section = ".text.switch.core.unblock")]
pub fn unblock_pipe_reader(task: AxTaskRef) {
    select_run_queue::<NoPreemptIrqSave>(&task).unblock_pipe_reader(task);
}

/// Handles periodic timer ticks for the task manager.
///
/// For example, advance scheduler states, checks timed events, etc.
#[cfg(feature = "irq")]
#[doc(cfg(feature = "irq"))]
pub fn on_timer_tick() {
    wake_expired_timers();
    scheduler_tick();
}

/// Wakes up all tasks whose sleep deadline has expired on the current CPU.
///
/// This is called on every timer interrupt, including the ones that are armed
/// before a periodic tick because some task asked for a shorter sleep. It does
/// not touch the scheduler's time-slice accounting, so a sub-tick wake-up does
/// not count as one extra tick.
#[cfg(feature = "irq")]
pub fn wake_expired_timers() {
    crate::timers::check_events();
}

/// Advances the scheduler time-slice accounting by one periodic tick.
#[cfg(feature = "irq")]
pub fn scheduler_tick() {
    use kernel_guard::NoOp;
    // Since irq and preemption are both disabled here,
    // we can get current run queue with the default `kernel_guard::NoOp`.
    current_run_queue::<NoOp>().scheduler_timer_tick();
}

/// Returns the next scheduling deadline, coalescing ticks on an uncontended CPU.
#[cfg(feature = "irq")]
pub fn scheduler_deadline(normal: u64, _now: u64) -> u64 {
    #[cfg(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    return current_run_queue::<NoPreemptIrqSave>().tick_deadline(normal, _now);
    #[cfg(not(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs"))))]
    normal
}

pub use crate::future::{next_deadline, set_armed_timer};
pub use crate::run_queue::drain_before_realtime;

/// Adds the given task to the run queue, returns the task reference.
pub fn spawn_task(task: TaskInner) -> AxTaskRef {
    let task_ref = task.into_arc();
    select_run_queue::<NoPreemptIrqSave>(&task_ref).add_task(task_ref.clone());
    task_ref
}

/// Registers a task before making it runnable, transferring the initial
/// strong reference to the run queue. The callback can publish weak handles
/// without racing a short-lived child's exit.
#[inline(always)]
pub fn spawn_registered_task(task: impl Into<PreparedTask>, register: impl FnOnce(&AxTaskRef)) {
    let prepared: PreparedTask = task.into();
    let task = prepared.finish();
    register(&task);
    select_run_queue::<NoPreemptIrqSave>(&task).add_task(task);
}

/// Spawns a new task with the given parameters.
///
/// Returns the task reference.
pub fn spawn_raw<F>(f: F, name: String, stack_size: usize) -> AxTaskRef
where
    F: FnOnce() + Send + 'static,
{
    spawn_task(TaskInner::new(f, name, stack_size))
}

/// Spawns a new task with the given name and the default stack size ([`axconfig::TASK_STACK_SIZE`]).
///
/// Returns the task reference.
pub fn spawn_with_name<F>(f: F, name: String) -> AxTaskRef
where
    F: FnOnce() + Send + 'static,
{
    spawn_raw(f, name, axconfig::TASK_STACK_SIZE)
}

/// Spawns a new task with the default parameters.
///
/// The default task name is an empty string. The default task stack size is
/// [`axconfig::TASK_STACK_SIZE`].
///
/// Returns the task reference.
pub fn spawn<F>(f: F) -> AxTaskRef
where
    F: FnOnce() + Send + 'static,
{
    spawn_with_name(f, String::new())
}

/// Set the priority for current task.
///
/// The range of the priority is dependent on the underlying scheduler. For
/// example, in the [CFS] scheduler, the priority is the nice value, ranging from
/// -20 to 19.
///
/// Returns `true` if the priority is set successfully.
///
/// [CFS]: https://en.wikipedia.org/wiki/Completely_Fair_Scheduler
pub fn set_priority(prio: isize) -> bool {
    current_run_queue::<NoPreemptIrqSave>().set_current_priority(prio)
}

/// Sets the scheduling policy, real-time priority, and reset-on-fork flag for
/// `task`, migrating it between run-queue buckets if it is already `Ready`.
pub fn set_task_sched_param(task: &AxTaskRef, policy: u8, prio: u8, reset_on_fork: bool) {
    select_run_queue::<NoPreemptIrqSave>(task).set_sched_param(task, policy, prio, reset_on_fork);
}

/// Set the affinity for the current task.
/// [`AxCpuMask`] is used to specify the CPU affinity.
/// Returns `true` if the affinity is set successfully.
///
/// TODO: support set the affinity for other tasks.
pub fn set_current_affinity(cpumask: AxCpuMask) -> bool {
    if cpumask.is_empty() {
        false
    } else {
        let curr = current().clone();

        curr.set_cpumask(cpumask);
        // After setting the affinity, we need to check if current cpu matches
        // the affinity. If not, we need to migrate the task to the correct CPU.
        #[cfg(feature = "smp")]
        if !cpumask.get(axhal::percpu::this_cpu_id()) {
            const MIGRATION_TASK_STACK_SIZE: usize = 4096;
            // Spawn a new migration task for migrating.
            let migration_task = TaskInner::new(
                move || crate::run_queue::migrate_entry(curr),
                "migration-task".into(),
                MIGRATION_TASK_STACK_SIZE,
            )
            .into_arc();

            // Migrate the current task to the correct CPU using the migration task.
            current_run_queue::<NoPreemptIrqSave>().migrate_current(migration_task);

            assert!(
                cpumask.get(axhal::percpu::this_cpu_id()),
                "Migration failed"
            );
        }
        true
    }
}

/// Current task gives up the CPU time voluntarily, and switches to another
/// ready task.
pub fn yield_now() {
    #[cfg(feature = "profile")]
    crate::profile::inc_task_yield();
    current_run_queue::<NoPreemptIrqSave>().yield_current();
    crate::run_queue::reap_exited_tasks();
}

/// Yield a UP user task without dropping and immediately reacquiring the
/// syscall guard. The caller must have dropped all other borrows and locks.
/// Match yield_now's scheduler and exit cleanup, including a self-selection.
#[inline]
pub fn yield_user_irq_off(guard: NoPreemptIrqSave) -> NoPreemptIrqSave {
    assert!(USER_WAIT_SUPPORTED);
    debug_assert!(!axhal::asm::irqs_enabled());
    #[cfg(feature = "preempt")]
    assert!(current().can_preempt(1));
    #[cfg(feature = "profile")]
    crate::profile::inc_task_yield();
    current_run_queue::<kernel_guard::NoOp>().yield_user_current();
    if crate::run_queue::has_exited_tasks() {
        drop(guard);
        crate::run_queue::reap_exited_tasks();
        return NoPreemptIrqSave::new();
    }
    guard
}

/// Current task is going to sleep for the given duration.
///
/// If the feature `irq` is not enabled, it uses busy-wait instead.
pub fn sleep(dur: core::time::Duration) {
    sleep_until(axhal::time::wall_time() + dur);
}

/// Current task is going to sleep, it will be woken up at the given deadline.
///
/// If the feature `irq` is not enabled, it uses busy-wait instead.
pub fn sleep_until(deadline: axhal::time::TimeValue) {
    #[cfg(feature = "irq")]
    crate::future::block_on(crate::future::sleep_until(deadline));
    #[cfg(not(feature = "irq"))]
    axhal::time::busy_wait_until(deadline);
}

/// Exits the current task.
pub fn exit(exit_code: i32) -> ! {
    current_run_queue::<NoPreemptIrqSave>().exit_current(exit_code)
}

// Call only after the final ready check, with no live run-queue or
// timer-tree borrow. The architecture handles pending interrupts at WFI.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr",
    not(feature = "sched-cfs"), any(target_arch = "riscv64", target_arch = "loongarch64")))]
#[inline]
pub(crate) fn idle_once(_guard: &NoPreemptIrqSave) {
    #[cfg(feature = "profile")]
    axhal::profile::on_idle_enter();
    #[cfg(target_arch = "riscv64")]
    axhal::asm::wait_for_irqs();
    #[cfg(target_arch = "loongarch64")]
    // SAFETY: entry is IRQ-masked and the interrupt handler skips IDLE
    // if the IRQ arrived immediately after enabling interrupts.
    unsafe { axhal::asm::loongarch_idle_once() };
    #[cfg(feature = "profile")]
    axhal::profile::on_idle_exit();
}

/// The idle task routine.
///
/// It runs an infinite loop that keeps calling [`yield_now()`].
pub fn run_idle() -> ! {
    loop {
        yield_now();
        trace!("idle task: waiting for IRQs...");
        #[cfg(feature = "irq")]
        {
            #[cfg(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
            if crate::future::poll_idle_realtime() {
                continue;
            }
            #[cfg(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
            if !crate::future::has_realtime_timer() {
                axhal::prepare_idle_pages();
            }
            #[cfg(not(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs"))))]
            axhal::prepare_idle_pages();
            cfg_if::cfg_if! {
                if #[cfg(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs"),
                    any(target_arch = "riscv64", target_arch = "loongarch64")))] {
                    // An IRQ during idle preparation may already have made
                    // a task runnable and programmed the next, later tick.
                    let guard = NoPreemptIrqSave::new();
                    if !current_run_queue::<kernel_guard::NoOp>().has_ready_tasks() {
                        idle_once(&guard);
                    }
                } else {
                    #[cfg(feature = "profile")]
                    axhal::profile::on_idle_enter();
                    axhal::asm::wait_for_irqs();
                    #[cfg(feature = "profile")]
                    axhal::profile::on_idle_exit();
                }
            }
        }
    }
}
