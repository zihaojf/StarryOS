use alloc::{
    boxed::Box,
    string::String,
    sync::{Arc, Weak},
};
#[cfg(feature = "preempt")]
use core::sync::atomic::AtomicUsize;
use core::{
    alloc::Layout,
    cell::{Cell, UnsafeCell},
    fmt,
    future::poll_fn,
    mem::ManuallyDrop,
    ops::Deref,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering},
    task::{Context, Poll},
};

use axhal::context::TaskContext;
#[cfg(feature = "tls")]
use axhal::tls::TlsArea;
use futures_util::task::AtomicWaker;
use kspin::SpinNoIrq;
use memory_addr::{VirtAddr, align_up_4k};

use crate::{AxCpuMask, AxTask, AxTaskRef, future::block_on};

/// A unique identifier for a thread.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct TaskId(u64);

/// The possible states of a task.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum TaskState {
    /// Task is running on some CPU.
    Running = 1,
    /// Task is ready to run on some scheduler's ready queue.
    Ready   = 2,
    /// Task is blocked (in the wait queue or timer list),
    /// and it has finished its scheduling process, it can be wake up by `notify()` on any run queue safely.
    Blocked = 3,
    /// Task is exited and waiting for being dropped.
    Exited  = 4,
}

/// User-defined task extended data.
#[cfg(feature = "task-ext")]
#[extern_trait::extern_trait(
    /// The impl proxy type for [`TaskExt`].
    pub AxTaskExt
)]
pub trait TaskExt {
    /// Replace one user task by another in one extension call. Kernel
    /// transitions still use the individual entry and exit hooks.
    fn on_switch_to(&self, next: &Self) {
        self.on_leave();
        next.on_enter();
    }

    /// Called when the task is switched in.
    fn on_enter(&self) {}
    /// Called when the task is switched out.
    fn on_leave(&self) {}
}

/// The inner task structure.
/// Normal time-sharing policy.
pub const SCHED_OTHER: u8 = 0;
/// First-in-first-out real-time policy.
pub const SCHED_FIFO: u8 = 1;
/// Round-robin real-time policy.
pub const SCHED_RR: u8 = 2;

// Group dispatch state without changing the drop order of the owned resources.
#[repr(C)]
pub struct TaskInner {
    #[cfg(feature = "preempt")]
    preempt_disable_count: AtomicUsize,
    state: AtomicU8,
    interrupted: AtomicBool,
    direct_parked: AtomicBool,
    #[cfg(feature = "preempt")]
    need_resched: AtomicBool,
    /// Scheduling policy, one of [`SCHED_OTHER`], [`SCHED_FIFO`], [`SCHED_RR`].
    sched_policy: AtomicU8,
    /// Real-time priority in `1..=99`; zero for normal tasks.
    rt_priority: AtomicU8,
    is_idle: bool,
    is_init: bool,

    id: AtomicU64,
    park_state: AtomicU64,
    /// Used to indicate the CPU ID where the task is running or will run.
    cpu_id: AtomicU32,
    exit_code: AtomicI32,
    /// Whether `SCHED_RESET_ON_FORK` is active (reset to `SCHED_OTHER` across fork).
    sched_reset_on_fork: AtomicBool,
    /// Used to indicate whether the task is running on a CPU.
    #[cfg(feature = "smp")]
    on_cpu: AtomicBool,

    // The switch reads the saved registers immediately after dispatch.
    // Keep them next to the scheduling flags and ahead of cold waiters.
    ctx: UnsafeCell<TaskContext>,
    name: SpinNoIrq<Arc<str>>,
    entry: Cell<Option<Box<dyn FnOnce()>>>,
    /// CPU affinity mask.
    cpumask: SpinNoIrq<AxCpuMask>,
    interrupt_waker: AtomicWaker,
    pub(crate) block_waker: SpinNoIrq<Option<Arc<crate::future::AxWaker>>>,
    self_weak: UnsafeCell<Option<Weak<crate::AxTask>>>,
    wait_for_exit: AtomicWaker,
    kstack: Option<TaskStack>,

    #[cfg(feature = "task-ext")]
    task_ext: Option<AxTaskExt>,
    #[cfg(feature = "tls")]
    tls: TlsArea,
}

/// A task that can still be configured before it is visible to other tasks.
/// Dropping it on a failed clone releases everything without registration.
pub struct PreparedTask {
    #[cfg(feature = "sched-rr")]
    task: AxTaskRef,
    #[cfg(not(feature = "sched-rr"))]
    task: TaskInner,
}

impl From<TaskInner> for PreparedTask {
    #[inline(always)]
    fn from(task: TaskInner) -> Self {
        #[cfg(feature = "sched-rr")]
        let task = task.into_private_arc();
        Self { task }
    }
}

impl PreparedTask {
    /// Get exclusive access to the new task until registration.
    #[inline(always)]
    pub fn task_mut(&mut self) -> &mut TaskInner {
        #[cfg(feature = "sched-rr")]
        {
            Arc::get_mut(&mut self.task).unwrap().inner_mut()
        }
        #[cfg(not(feature = "sched-rr"))]
        {
            &mut self.task
        }
    }

    #[inline(always)]
    pub(crate) fn finish(self) -> AxTaskRef {
        #[cfg(feature = "sched-rr")]
        {
            TaskInner::install_self_weak(self.task)
        }
        #[cfg(not(feature = "sched-rr"))]
        {
            self.task.into_arc()
        }
    }
}

impl TaskId {
    fn new() -> Self {
        static ID_COUNTER: AtomicU64 = AtomicU64::new(1);
        Self(ID_COUNTER.fetch_add(1, Ordering::Relaxed))
    }

    /// Convert the task ID to a `u64`.
    pub const fn as_u64(&self) -> u64 {
        self.0
    }
}

impl From<u8> for TaskState {
    #[inline]
    fn from(state: u8) -> Self {
        match state {
            1 => Self::Running,
            2 => Self::Ready,
            3 => Self::Blocked,
            4 => Self::Exited,
            _ => unreachable!(),
        }
    }
}

unsafe impl Send for TaskInner {}
unsafe impl Sync for TaskInner {}

impl TaskInner {
    /// Create a new task with the given entry function and stack size.
    pub fn new<F>(entry: F, name: String, stack_size: usize) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        Self::new_shared(entry, Arc::from(name.as_str()), stack_size)
    }

    /// Create a new task with a shared name reference, avoiding heap copies
    /// when cloning threads.
    #[inline]
    pub fn new_shared<F>(entry: F, name: Arc<str>, stack_size: usize) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        let id = TaskId::new();
        crate::run_queue::reap_exited_tasks();
        let kstack = TaskStack::alloc(align_up_4k(stack_size));
        let entry = Box::new(entry);
        // Avoid carrying a freshly zeroed CPU context across allocations.
        let mut t = Self::new_common(id, name);
        debug!("new task: {}", t.id_name());

        #[cfg(feature = "tls")]
        let tls = VirtAddr::from(t.tls.tls_ptr() as usize);
        #[cfg(not(feature = "tls"))]
        let tls = VirtAddr::from(0);

        t.entry = Cell::new(Some(entry));
        t.ctx_mut()
            .init(task_entry as *const () as usize, kstack.top(), tls);
        t.kstack = Some(kstack);
        t
    }

    /// Gets the ID of the task.
    #[inline(always)]
    pub fn id(&self) -> TaskId {
        TaskId(self.id.load(Ordering::Relaxed))
    }

    /// Assigns a fresh ID to a parked worker task before republishing it.
    #[cfg(not(feature = "smp"))]
    #[inline(always)]
    pub fn renew_id(&self) -> TaskId {
        let id = TaskId::new();
        self.id.store(id.as_u64(), Ordering::Relaxed);
        id
    }

    /// Clones the shared task name handle without allocating a `String`.
    #[inline]
    pub fn clone_name(&self) -> Arc<str> {
        self.name.lock().clone()
    }

    /// Visits the task name without allocating a temporary `String`.
    pub fn with_name<R>(&self, f: impl FnOnce(&str) -> R) -> R {
        f(&self.name.lock())
    }

    /// Gets the name of the task.
    pub fn name(&self) -> String {
        String::from(&**self.name.lock())
    }

    /// Set the name of the task.
    pub fn set_name(&self, name: &str) {
        *self.name.lock() = Arc::from(name);
    }

    /// Get a combined string of the task ID and name.
    pub fn id_name(&self) -> alloc::string::String {
        alloc::format!("Task({}, {:?})", self.id().as_u64(), self.name())
    }

    /// Wait for the task to exit, and return the exit code.
    ///
    /// It will return immediately if the task has already exited (but not dropped).
    pub fn join(&self) -> i32 {
        block_on(poll_fn(|cx| {
            if self.state() == TaskState::Exited {
                return Poll::Ready(self.exit_code.load(Ordering::Acquire));
            }
            self.wait_for_exit.register(cx.waker());
            Poll::Pending
        }))
    }

    /// Returns a reference to the task extended data.
    #[cfg(feature = "task-ext")]
    pub fn task_ext(&self) -> Option<&AxTaskExt> {
        self.task_ext.as_ref()
    }

    /// Returns a mutable reference to the task extended data.
    #[cfg(feature = "task-ext")]
    pub fn task_ext_mut(&mut self) -> &mut Option<AxTaskExt> {
        &mut self.task_ext
    }

    /// Returns a mutable reference to the task context.
    #[inline]
    pub const fn ctx_mut(&mut self) -> &mut TaskContext {
        self.ctx.get_mut()
    }

    /// Returns the top address of the kernel stack.
    #[inline]
    pub const fn kernel_stack_top(&self) -> Option<VirtAddr> {
        match &self.kstack {
            Some(s) => Some(s.top()),
            None => None,
        }
    }

    /// Returns the CPU ID where the task is running or will run.
    ///
    /// Note: the task may not be running on the CPU, it just exists in the run queue.
    #[inline]
    pub fn cpu_id(&self) -> u32 {
        self.cpu_id.load(Ordering::Acquire)
    }

    /// Gets the cpu affinity mask of the task.
    ///
    /// Returns the cpu affinity mask of the task in type [`AxCpuMask`].
    #[inline]
    pub fn cpumask(&self) -> AxCpuMask {
        *self.cpumask.lock()
    }

    /// Sets the cpu affinity mask of the task.
    ///
    /// # Arguments
    /// `cpumask` - The cpu affinity mask to be set in type [`AxCpuMask`].
    #[inline]
    pub fn set_cpumask(&self, cpumask: AxCpuMask) {
        *self.cpumask.lock() = cpumask
    }

    /// Polls whether the task has been interrupted.
    #[inline]
    pub fn poll_interrupt(&self, cx: &Context) -> Poll<()> {
        if self.take_interrupt() {
            Poll::Ready(())
        } else {
            self.interrupt_waker.register(cx.waker());
            if self.take_interrupt() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    #[inline]
    pub fn take_interrupt(&self) -> bool {
        #[cfg(feature = "smp")]
        {
            self.interrupted.load(Ordering::Acquire) && self.interrupted.swap(false, Ordering::AcqRel)
        }
        #[cfg(not(feature = "smp"))]
        {
            if self.interrupted.load(Ordering::Relaxed) {
                self.interrupted.store(false, Ordering::Relaxed);
                true
            } else {
                false
            }
        }
    }

    #[inline]
    pub(crate) fn is_interrupted_seqcst(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    #[inline]
    pub fn weak_ref(&self) -> Weak<crate::AxTask> {
        unsafe { &*self.self_weak.get() }
            .as_ref()
            .expect("TaskInner not yet in Arc")
            .clone()
    }

    #[inline]
    pub fn begin_park(&self) -> u64 {
        let cur = self.park_state.load(Ordering::Relaxed);
        let next_seq = (cur >> 1).wrapping_add(1);
        self.park_state.store(next_seq << 1, Ordering::Release);
        next_seq
    }

    #[inline]
    pub fn complete_park(&self, seq: u64) -> bool {
        self.park_state
            .compare_exchange(seq << 1, (seq << 1) | 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    #[inline]
    pub fn cancel_park(&self, seq: u64) -> bool {
        self.park_state
            .compare_exchange(
                seq << 1,
                seq.wrapping_add(1) << 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    #[inline]
    pub fn is_park_woken(&self, seq: u64) -> bool {
        self.park_state.load(Ordering::Acquire) == ((seq << 1) | 1)
    }

    #[inline]
    pub(crate) fn set_direct_parked(&self, parked: bool) {
        self.direct_parked.store(parked, Ordering::Release);
    }

    // With IRQs masked on the sole CPU no wake or signal can race the
    // publication of a local wait. Leave an existing interrupt for the
    // caller to consume. The SMP wait protocol has separate ordering.
    #[cfg(not(feature = "smp"))]
    #[inline]
    pub(crate) fn begin_local_wait(&self) -> bool {
        if self.interrupted.load(Ordering::Relaxed) {
            return false;
        }
        self.direct_parked.store(true, Ordering::Relaxed);
        self.state.store(TaskState::Blocked as u8, Ordering::Relaxed);
        true
    }

    #[cfg(not(feature = "smp"))]
    #[inline]
    pub(crate) fn end_local_wait(&self) {
        self.direct_parked.store(false, Ordering::Relaxed);
    }

    // Paired with begin_local_wait under the single-CPU queue guard.
    // Compare the state byte directly, including the already-woken case.
    #[cfg(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    #[inline]
    pub(crate) fn try_ready_local(&self) -> bool {
        if self.state.load(Ordering::Relaxed) != TaskState::Blocked as u8 {
            return false;
        }
        self.state.store(TaskState::Ready as u8, Ordering::Relaxed);
        true
    }

    /// Whether a nonblocking return must go through the scheduler checks.
    #[inline]
    pub fn user_return_pending(&self) -> bool {
        #[cfg(feature = "preempt")]
        if self.is_need_resched() {
            return true;
        }
        #[cfg(all(feature = "irq", not(feature = "smp")))]
        if crate::future::has_realtime_timer() {
            return true;
        }
        self.interrupted.load(Ordering::Relaxed)
    }

    /// One bounded synchronous operation may proceed before a future
    /// deadline. Its caller must check again after the operation and may
    /// not retain this result across an interrupt or a scheduling point.
    #[inline]
    pub fn bounded_return_pending(&self) -> bool {
        #[cfg(feature = "preempt")]
        if self.is_need_resched() {
            return true;
        }
        self.interrupted.load(Ordering::Relaxed) || crate::future::rt_timer_due()
    }

    /// Clears the interrupt state of the task.
    #[inline]
    pub fn clear_interrupt(&self) {
        if self.interrupted.load(Ordering::Relaxed) {
            self.interrupted.store(false, Ordering::Release);
        }
    }

    /// Interrupts the task.
    #[inline]
    pub fn interrupt(&self) {
        self.interrupted.store(true, Ordering::SeqCst);
        if self.direct_parked.load(Ordering::Acquire)
            && let Some(weak) = unsafe { &*self.self_weak.get() }
            && let Some(task) = weak.upgrade()
        {
            crate::api::unblock_task(&task);
        }
        self.interrupt_waker.wake();
    }
}

// private methods
impl TaskInner {
    #[inline(always)]
    fn new_common(id: TaskId, name: Arc<str>) -> Self {
        Self {
            id: AtomicU64::new(id.as_u64()),
            name: SpinNoIrq::new(name),
            is_idle: false,
            is_init: false,
            entry: Cell::new(None),
            state: AtomicU8::new(TaskState::Ready as u8),
            // Tasks are normal time-sharing tasks unless they ask for more.
            sched_policy: AtomicU8::new(SCHED_OTHER),
            rt_priority: AtomicU8::new(0),
            sched_reset_on_fork: AtomicBool::new(false),
            // By default, the task is allowed to run on all CPUs.
            cpumask: SpinNoIrq::new(crate::api::cpu_mask_full()),
            cpu_id: AtomicU32::new(0),
            #[cfg(feature = "smp")]
            on_cpu: AtomicBool::new(false),
            #[cfg(feature = "preempt")]
            need_resched: AtomicBool::new(false),
            #[cfg(feature = "preempt")]
            preempt_disable_count: AtomicUsize::new(0),
            interrupted: AtomicBool::new(false),
            interrupt_waker: AtomicWaker::new(),
            block_waker: SpinNoIrq::new(None),
            direct_parked: AtomicBool::new(false),
            park_state: AtomicU64::new(0),
            self_weak: UnsafeCell::new(None),
            exit_code: AtomicI32::new(0),
            wait_for_exit: AtomicWaker::new(),
            kstack: None,
            ctx: UnsafeCell::new(TaskContext::new()),
            #[cfg(feature = "task-ext")]
            task_ext: None,
            #[cfg(feature = "tls")]
            tls: TlsArea::alloc(),
        }
    }

    /// Creates an "init task" using the current CPU states, to use as the
    /// current task.
    ///
    /// As it is the current task, no other task can switch to it until it
    /// switches out.
    ///
    /// And there is no need to set the `entry`, `kstack` or `tls` fields, as
    /// they will be filled automatically when the task is switches out.
    pub(crate) fn new_init(name: String) -> Self {
        let mut t = Self::new_common(TaskId::new(), Arc::from(name.as_str()));
        t.is_init = true;
        #[cfg(feature = "smp")]
        t.set_on_cpu(true);
        t
    }

    /// Only scheduler bootstrap may designate an idle task. Ordinary tasks
    /// can inherit an arbitrary display name across fork.
    pub(crate) fn into_idle(mut self) -> AxTaskRef {
        self.is_idle = true;
        self.into_arc()
    }

    #[inline(always)]
    pub(crate) fn into_arc(self) -> AxTaskRef {
        Self::install_self_weak(self.into_private_arc())
    }

    // Build the scheduler object with no weak handles. The caller can still
    // obtain exclusive access until install_self_weak publishes the backlink.
    #[inline(always)]
    fn into_private_arc(self) -> AxTaskRef {
        #[cfg(not(feature = "smp"))]
        let empty = TASK_SLOTS.lock().take();
        #[cfg(not(feature = "smp"))]
        {
            #[cfg(feature = "profile")]
            if empty.is_some() {
                crate::profile::TASK_REUSED.fetch_add(1, Ordering::Relaxed);
            }
            let mut slot = empty.unwrap_or_else(Arc::<AxTask>::new_uninit);
            #[cfg(feature = "sched-rr")]
            AxTask::write_into(Arc::get_mut(&mut slot).unwrap(), self);
            #[cfg(not(feature = "sched-rr"))]
            Arc::get_mut(&mut slot).unwrap().write(AxTask::new(self));
            // SAFETY: written above with a fresh context and a new TaskId.
            unsafe { slot.assume_init() }
        }
        #[cfg(feature = "smp")]
        {
            Arc::new(AxTask::new(self))
        }
    }

    #[inline(always)]
    fn install_self_weak(task: AxTaskRef) -> AxTaskRef {
        // SAFETY: this is the only handle to the new task. The cell is written
        // exactly once and only read after this function returns.
        unsafe {
            *task.self_weak.get() = Some(Arc::downgrade(&task));
        }
        task
    }

    /// Returns the current state of the task.
    #[inline]
    pub fn state(&self) -> TaskState {
        self.state.load(Ordering::Acquire).into()
    }

    #[inline]
    pub(crate) fn set_state(&self, state: TaskState) {
        self.state.store(state as u8, Ordering::Release)
    }

    #[inline]
    pub(crate) fn state_seqcst_block(&self) {
        self.state.store(TaskState::Blocked as u8, Ordering::SeqCst);
    }

    /// Transition the task state from `current_state` to `new_state`,
    /// Returns `true` if the current state is `current_state` and the state is successfully set to `new_state`,
    /// otherwise returns `false`.
    #[inline]
    pub(crate) fn transition_state(&self, current_state: TaskState, new_state: TaskState) -> bool {
        self.state
            .compare_exchange(
                current_state as u8,
                new_state as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    #[inline]
    pub(crate) fn is_running(&self) -> bool {
        matches!(self.state(), TaskState::Running)
    }

    #[inline]
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self.state(), TaskState::Ready)
    }

    #[inline]
    pub(crate) const fn is_init(&self) -> bool {
        self.is_init
    }

    #[inline]
    pub(crate) const fn is_idle(&self) -> bool {
        self.is_idle
    }

    /// Returns the scheduling policy of this task.
    #[inline]
    pub fn sched_policy(&self) -> u8 {
        self.sched_policy.load(Ordering::Acquire)
    }

    /// Returns the real-time priority of this task, zero for normal tasks.
    #[inline]
    pub fn rt_priority(&self) -> u8 {
        self.rt_priority.load(Ordering::Acquire)
    }

    /// Returns whether this task is scheduled with a real-time policy.
    #[inline]
    pub fn is_realtime(&self) -> bool {
        matches!(self.sched_policy(), SCHED_FIFO | SCHED_RR)
    }

    /// Sets the scheduling policy and the real-time priority of this task.
    ///
    /// Normal tasks always have priority 0, real-time tasks use `1..=99`.
    pub fn set_sched_param(&self, policy: u8, prio: u8) {
        self.sched_policy.store(policy, Ordering::Release);
        let prio = if policy == SCHED_OTHER { 0 } else { prio };
        self.rt_priority.store(prio, Ordering::Release);
    }

    /// Returns whether `SCHED_RESET_ON_FORK` is set for this task.
    #[inline]
    pub fn sched_reset_on_fork(&self) -> bool {
        self.sched_reset_on_fork.load(Ordering::Acquire)
    }

    /// Sets whether `SCHED_RESET_ON_FORK` is set for this task.
    #[inline]
    pub fn set_sched_reset_on_fork(&self, reset: bool) {
        self.sched_reset_on_fork.store(reset, Ordering::Release);
    }

    /// Returns whether this task should preempt the running task as soon as it
    /// becomes runnable again.
    ///
    /// This is what bounds wake-up latency for real-time threads: a task that
    /// is only woken up but never preempts has to wait for the running task to
    /// use up its time slice.
    pub(crate) fn should_preempt_current(&self) -> bool {
        let curr = crate::current();
        curr.is_idle() || self.rt_priority() > curr.rt_priority()
    }

    #[inline]
    #[cfg(feature = "preempt")]
    pub(crate) fn is_need_resched(&self) -> bool {
        #[cfg(feature = "smp")]
        {
            self.need_resched.load(Ordering::Acquire)
        }
        #[cfg(not(feature = "smp"))]
        {
            self.need_resched.load(Ordering::Relaxed)
        }
    }

    #[inline(always)]
    #[cfg(feature = "preempt")]
    pub(crate) fn set_preempt_pending(&self, pending: bool) {
        #[cfg(feature = "smp")]
        self.need_resched.store(pending, Ordering::Release);
        #[cfg(not(feature = "smp"))]
        self.need_resched.store(pending, Ordering::Relaxed);
    }

    #[inline(always)]
    #[cfg(feature = "preempt")]
    pub(crate) fn can_preempt(&self, current_disable_count: usize) -> bool {
        #[cfg(feature = "smp")]
        {
            self.preempt_disable_count.load(Ordering::Acquire) == current_disable_count
        }
        #[cfg(not(feature = "smp"))]
        {
            self.preempt_disable_count.load(Ordering::Relaxed) == current_disable_count
        }
    }

    #[inline(always)]
    #[cfg(feature = "preempt")]
    pub(crate) fn disable_preempt(&self) {
        #[cfg(feature = "smp")]
        {
            self.preempt_disable_count.fetch_add(1, Ordering::Release);
        }
        #[cfg(not(feature = "smp"))]
        {
            let prev = self.preempt_disable_count.load(Ordering::Relaxed);
            self.preempt_disable_count.store(prev + 1, Ordering::Relaxed);
            core::sync::atomic::compiler_fence(Ordering::Acquire);
        }
    }

    #[inline(always)]
    #[cfg(feature = "preempt")]
    pub(crate) fn enable_preempt(&self, resched: bool) {
        #[cfg(feature = "smp")]
        let reached_zero = self.preempt_disable_count.fetch_sub(1, Ordering::Release) == 1;
        #[cfg(not(feature = "smp"))]
        let reached_zero = {
            core::sync::atomic::compiler_fence(Ordering::Release);
            let prev = self.preempt_disable_count.load(Ordering::Relaxed);
            self.preempt_disable_count.store(prev - 1, Ordering::Relaxed);
            prev == 1
        };
        if reached_zero && resched && self.is_need_resched() {
            // If current task is pending to be preempted, do rescheduling.
            Self::current_check_preempt_pending();
        }
    }

    #[cfg(feature = "preempt")]
    #[cold]
    #[inline(never)]
    pub(crate) fn current_check_preempt_pending() {
        use kernel_guard::NoPreemptIrqSave;
        let curr = crate::current();
        if curr.need_resched.load(Ordering::Acquire) && curr.can_preempt(0) {
            // Note: if we want to print log msg during `preempt_resched`, we have to
            // disable preemption here, because the axlog may cause preemption.
            {
                let mut rq = crate::current_run_queue::<NoPreemptIrqSave>();
                if curr.need_resched.load(Ordering::Acquire) {
                    rq.preempt_resched()
                }
            }
            crate::run_queue::reap_exited_tasks();
        }
    }

    /// Notify all tasks that join on this task.
    pub(crate) fn notify_exit(&self, exit_code: i32) {
        self.set_state(TaskState::Exited);
        self.exit_code.store(exit_code, Ordering::Release);
        self.wait_for_exit.wake();
    }

    #[inline]
    pub(crate) const unsafe fn ctx_mut_ptr(&self) -> *mut TaskContext {
        self.ctx.get()
    }

    /// Set the CPU ID where the task is running or will run.
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn set_cpu_id(&self, cpu_id: u32) {
        self.cpu_id.store(cpu_id, Ordering::Release);
    }

    /// Returns whether the task is running on a CPU.
    ///
    /// It is used to protect the task from being moved to a different run queue
    /// while it has not finished its scheduling process.
    /// The `on_cpu field is set to `true` when the task is preparing to run on a CPU,
    /// and it is set to `false` when the task has finished its scheduling process in `clear_prev_task_on_cpu()`.
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn on_cpu(&self) -> bool {
        self.on_cpu.load(Ordering::Acquire)
    }

    /// Sets whether the task is running on a CPU.
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn set_on_cpu(&self, on_cpu: bool) {
        self.on_cpu.store(on_cpu, Ordering::Release)
    }
}

impl fmt::Debug for TaskInner {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("TaskInner")
            .field("id", &self.id())
            .field("name", &self.name)
            .field("state", &self.state())
            .finish()
    }
}

impl Drop for TaskInner {
    fn drop(&mut self) {
        debug!("task drop: {}", self.id_name());
    }
}

const KSTACK_POOL_CAP: usize = 32;

// Keep only *uninitialized* allocations. Queue links, extensions, the CPU
// context, waiters and identity must all have normal destruction semantics.
#[cfg(not(feature = "smp"))]
type EmptyTask = Arc<core::mem::MaybeUninit<AxTask>>;

#[cfg(not(feature = "smp"))]
struct TaskSlots {
    slots: [Option<EmptyTask>; KSTACK_POOL_CAP],
    len: usize,
}

#[cfg(not(feature = "smp"))]
impl TaskSlots {
    fn take(&mut self) -> Option<EmptyTask> {
        self.len = self.len.checked_sub(1)?;
        self.slots[self.len].take()
    }

    fn put(&mut self, slot: EmptyTask) -> Option<EmptyTask> {
        if self.len == self.slots.len() { return Some(slot); }
        self.slots[self.len] = Some(slot);
        self.len += 1;
        None
    }
}

#[cfg(not(feature = "smp"))]
static TASK_SLOTS: SpinNoIrq<TaskSlots> = SpinNoIrq::new(TaskSlots {
    slots: [const { None }; KSTACK_POOL_CAP],
    len: 0,
});

#[cfg(not(feature = "smp"))]
pub(crate) fn recycle_exited(mut task: AxTaskRef) {
    // Reaper observed one strong and only the self weak reference while
    // holding the UP queue guard. Nobody can resurrect or observe this task.
    debug_assert_eq!(task.state(), TaskState::Exited);
    if Arc::strong_count(&task) != 1 || Arc::weak_count(&task) != 1 { return; }
    // SAFETY: the sole strong owner is the reaper. Remove the internal
    // weak back-reference before asking Arc for exclusive access.
    unsafe { (*task.self_weak.get()).take() };
    if Arc::get_mut(&mut task).is_none() { return; }
    // SAFETY: MaybeUninit<T> has the layout of T. Keep the same unique
    // Arc allocation and destroy its initialized payload exactly once.
    let mut slot: EmptyTask = unsafe { Arc::from_raw(Arc::into_raw(task).cast()) };
    unsafe { Arc::get_mut(&mut slot).unwrap().assume_init_drop() };
    let overflow = TASK_SLOTS.lock().put(slot);
    drop(overflow);
}

struct KstackPool {
    // Kernel workers and user threads can request different stack sizes.
    // Never let one cold stack pin the entire pool to its size.
    stacks: [(usize, usize); KSTACK_POOL_CAP],
    len: usize,
}

impl KstackPool {
    const fn new() -> Self {
        Self {
            stacks: [(0, 0); KSTACK_POOL_CAP],
            len: 0,
        }
    }

    fn take(&mut self, size: usize) -> Option<usize> {
        let index = self.stacks[..self.len].iter().rposition(|&(_, s)| s == size)?;
        let (addr, _) = self.stacks[index];
        self.len -= 1;
        if index != self.len {
            self.stacks[index] = self.stacks[self.len];
        }
        Some(addr)
    }

    fn put(&mut self, addr: usize, size: usize) -> Option<(usize, usize)> {
        if self.len < KSTACK_POOL_CAP {
            self.stacks[self.len] = (addr, size);
            self.len += 1;
            None
        } else {
            // Keep the newest stack hot even on a change of size class.
            Some(core::mem::replace(&mut self.stacks[self.len - 1], (addr, size)))
        }
    }
}

static KSTACK_POOL: SpinNoIrq<KstackPool> = SpinNoIrq::new(KstackPool::new());

struct TaskStack {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl TaskStack {
    pub fn alloc(size: usize) -> Self {
        let layout = Layout::from_size_align(size, 16).unwrap();
        if let Some(addr) = KSTACK_POOL.lock().take(size) {
            #[cfg(feature = "profile")]
            crate::profile::STACK_REUSED.fetch_add(1, Ordering::Relaxed);
            return Self {
                ptr: unsafe { NonNull::new_unchecked(addr as *mut u8) },
                layout,
            };
        }
        Self {
            ptr: NonNull::new(unsafe { alloc::alloc::alloc(layout) }).unwrap(),
            layout,
        }
    }

    pub const fn top(&self) -> VirtAddr {
        unsafe { core::mem::transmute(self.ptr.as_ptr().add(self.layout.size())) }
    }
}

impl Drop for TaskStack {
    fn drop(&mut self) {
        let evicted = KSTACK_POOL.lock().put(self.ptr.as_ptr() as usize, self.layout.size());
        if let Some((addr, size)) = evicted {
            // All cached allocations used this alignment. The evicted stack
            // can differ in size from the one being returned.
            let layout = Layout::from_size_align(size, 16).unwrap();
            unsafe { alloc::alloc::dealloc(addr as *mut u8, layout) }
        }
    }
}

/// A wrapper of [`AxTaskRef`] as the current task.
///
/// It won't change the reference count of the task when created or dropped.
pub struct CurrentTask(ManuallyDrop<AxTaskRef>);

impl CurrentTask {
    pub(crate) fn try_get() -> Option<Self> {
        let ptr: *const super::AxTask = axhal::percpu::current_task_ptr();
        if !ptr.is_null() {
            Some(Self(unsafe { ManuallyDrop::new(AxTaskRef::from_raw(ptr)) }))
        } else {
            None
        }
    }

    pub(crate) fn get() -> Self {
        Self::try_get().expect("current task is uninitialized")
    }

    /// Clone the inner `AxTaskRef`.
    #[allow(clippy::should_implement_trait)]
    pub fn clone(&self) -> AxTaskRef {
        self.0.deref().clone()
    }

    /// Returns `true` if the current task is the same as `other`.
    pub fn ptr_eq(&self, other: &AxTaskRef) -> bool {
        Arc::ptr_eq(&self.0, other)
    }

    pub(crate) unsafe fn init_current(init_task: AxTaskRef) {
        assert!(init_task.is_init());
        #[cfg(feature = "tls")]
        unsafe {
            axhal::asm::write_thread_pointer(init_task.tls.tls_ptr() as usize)
        };
        let ptr = Arc::into_raw(init_task);
        unsafe {
            axhal::percpu::set_current_task_ptr(ptr);
        }
    }

    // The run queue already captured the current CPU's non-owning handle.
    // The caller must hold IRQ exclusion and keep prev pinned across the
    // switch. Release exactly the reference installed by Arc::into_raw.
    pub(crate) unsafe fn set_current(prev: &Self, next: AxTaskRef) {
        unsafe { Arc::decrement_strong_count(Arc::as_ptr(prev)) };
        let ptr = Arc::into_raw(next);
        unsafe {
            axhal::percpu::set_current_task_ptr(ptr);
        }
    }
}

impl Deref for CurrentTask {
    type Target = AxTaskRef;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

extern "C" fn task_entry() -> ! {
    #[cfg(feature = "smp")]
    unsafe {
        // Clear the prev task on CPU before running the task entry function.
        crate::run_queue::clear_prev_task_on_cpu();
    }
    // Enable irq (if feature "irq" is enabled) before running the task entry function.
    #[cfg(feature = "irq")]
    axhal::asm::enable_irqs();
    crate::run_queue::reap_exited_tasks();
    let task = crate::current();
    if let Some(entry) = task.entry.take() {
        entry()
    }
    crate::exit(0);
}
