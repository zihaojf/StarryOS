//! User task management.

mod credentials;
mod futex;
mod ops;
mod resources;
mod signal;
mod stat;
mod timer;
mod user;

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::{
    cell::RefCell,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use axpoll::PollSet;
use axsync::{Mutex, spin::SpinNoIrq};
use axtask::{TaskExt, TaskInner};
pub(crate) use credentials::{Credentials, Ids};
use extern_trait::extern_trait;
use scope_local::{ActiveScope, Scope};
use NoPreemptRwLock as RwLock;
use starry_process::Process;
use starry_signal::{
    Signo,
    api::{ProcessSignalManager, SignalActions, ThreadSignalManager},
};

pub use self::{futex::*, ops::*, resources::*, signal::*, stat::*, timer::*, user::*};
use crate::{file::SharedFileTable, mm::AddrSpace};

///  A wrapper type that assumes the inner type is `Sync`.
#[repr(transparent)]
pub struct AssumeSync<T>(pub T);

unsafe impl<T> Sync for AssumeSync<T> {}

impl<T> Deref for AssumeSync<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// An RwLock that disables preemption while held so a holder on UP cannot be
/// preempted by a real-time or peer thread and cause a spinlock livelock.
/// On single-CPU (`!smp`), disabling preemption already provides mutual
/// exclusion across tasks (never accessed from IRQ handlers), avoiding all
/// atomic RMW instructions on hot FD table lookups.
pub struct NoPreemptRwLock<T>(spin::RwLock<T>);

pub struct NoPreemptRwLockReadGuard<'a, T> {
    lock: &'a spin::RwLock<T>,
    guard: Option<spin::RwLockReadGuard<'a, T>>,
    _no_preempt: kernel_guard::NoPreempt,
}

pub struct NoPreemptRwLockWriteGuard<'a, T> {
    lock: &'a spin::RwLock<T>,
    guard: Option<spin::RwLockWriteGuard<'a, T>>,
    _no_preempt: kernel_guard::NoPreempt,
}

impl<T> Deref for NoPreemptRwLockReadGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        if axtask::SINGLE_CPU {
            // SAFETY: Single-CPU with preemption disabled; no IRQ accesses this lock.
            unsafe { &*self.lock.as_mut_ptr() }
        } else {
            self.guard.as_deref().unwrap()
        }
    }
}

impl<T> Deref for NoPreemptRwLockWriteGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        if axtask::SINGLE_CPU {
            unsafe { &*self.lock.as_mut_ptr() }
        } else {
            self.guard.as_deref().unwrap()
        }
    }
}

impl<T> DerefMut for NoPreemptRwLockWriteGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        if axtask::SINGLE_CPU {
            // SAFETY: Single-CPU with preemption disabled; exclusive writer.
            unsafe { &mut *self.lock.as_mut_ptr() }
        } else {
            self.guard.as_deref_mut().unwrap()
        }
    }
}

impl<T> NoPreemptRwLock<T> {
    #[inline]
    pub const fn new(val: T) -> Self {
        Self(spin::RwLock::new(val))
    }

    #[inline(always)]
    pub unsafe fn read_irq_off(&self, _guard: &kernel_guard::NoPreemptIrqSave) -> &T {
        debug_assert!(axtask::SINGLE_CPU && !axhal::asm::irqs_enabled());
        // SAFETY: Single-CPU with preemption and IRQs disabled; no writer can run.
        unsafe { &*self.0.as_mut_ptr() }
    }

    #[inline]
    pub fn read(&self) -> NoPreemptRwLockReadGuard<'_, T> {
        let _no_preempt = kernel_guard::NoPreempt::new();
        let guard = if axtask::SINGLE_CPU {
            None
        } else {
            Some(self.0.read())
        };
        NoPreemptRwLockReadGuard {
            lock: &self.0,
            guard,
            _no_preempt,
        }
    }

    #[inline]
    pub fn write(&self) -> NoPreemptRwLockWriteGuard<'_, T> {
        let _no_preempt = kernel_guard::NoPreempt::new();
        let guard = if axtask::SINGLE_CPU {
            None
        } else {
            Some(self.0.write())
        };
        NoPreemptRwLockWriteGuard {
            lock: &self.0,
            guard,
            _no_preempt,
        }
    }

    #[inline]
    pub fn try_write(&self) -> Option<NoPreemptRwLockWriteGuard<'_, T>> {
        let _no_preempt = kernel_guard::NoPreempt::new();
        let guard = if axtask::SINGLE_CPU {
            None
        } else {
            Some(self.0.try_write()?)
        };
        Some(NoPreemptRwLockWriteGuard {
            lock: &self.0,
            guard,
            _no_preempt,
        })
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }

    #[inline]
    pub fn writer_count(&self) -> usize {
        if axtask::SINGLE_CPU {
            0
        } else {
            self.0.writer_count()
        }
    }

    #[inline]
    pub fn as_mut_ptr(&self) -> *mut T {
        self.0.as_mut_ptr()
    }
}

impl<T: Default> Default for NoPreemptRwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

/// One parent, one child. Keep the completion independent of their task
/// lifetimes so neither a fast exit nor an early wake can lose the handoff.
#[derive(Default)]
pub(crate) struct VforkDone {
    finished: AtomicBool,
    waiters: axtask::WaitQueue,
}

impl VforkDone {
    pub(crate) fn wait(&self) {
        self.waiters.wait_until(|| self.finished.load(Ordering::Acquire));
    }

    fn complete(&self) {
        if !self.finished.swap(true, Ordering::Release) {
            self.waiters.notify_one(false);
        }
    }
}

/// The inner data of a thread.
// Group the per-thread handles, delivery and return flags used at a wake-up.
#[repr(C)]
pub struct Thread {
    /// The process data shared by all threads in the process.
    pub proc_data: Arc<ProcessData>,
    /// CLONE_FILES shares the table. Unsharing replaces only this thread's handle.
    pub file_table: RwLock<SharedFileTable>,
    /// The thread-level signal manager
    pub signal: Arc<ThreadSignalManager>,
    // Only the currently enrolled pipe writer may publish to this mailbox.
    pipe_word: AtomicU64,
    pipe_len: AtomicU8,
    /// Ready to exit
    exit: AtomicBool,
    /// Current timer accounting state (`TimerState as u8`).
    pub timer_state: AtomicU8,
    /// Whether any interval timer (`ITIMER_*`) is armed on this thread.
    pub timers_armed: AtomicBool,
    pub real_timer_armed: AtomicBool,
    /// Indicates whether the thread is currently accessing user memory.
    accessing_user_memory: AtomicBool,
    /// The OOM score adjustment value.
    oom_score_adj: AtomicI32,

    /// Time manager
    ///
    /// This is assumed to be `Sync` because it's only borrowed mutably during
    /// context switches, which is exclusive to the current thread.
    pub time: AssumeSync<RefCell<TimeManager>>,

    pub(crate) credentials: RwLock<Credentials>,
    /// The clear thread tid field
    ///
    /// See <https://manpages.debian.org/unstable/manpages-dev/set_tid_address.2.en.html#clear_child_tid>
    ///
    /// When the thread exits, the kernel clears the word at this address if it
    /// is not NULL.
    clear_child_tid: AtomicUsize,
    /// The head of the robust list
    robust_list_head: AtomicUsize,
    vfork: Option<Arc<VforkDone>>,
    /// Only a thread pidfd needs exit state that outlives the task.
    exit_watch: SpinNoIrq<Option<ThreadExitWatch>>,
    pub(crate) pool_eligible: AtomicBool,
    pub(crate) park_state: AtomicU8,
    // Only the clone creator (before registration) and the new task's
    // entry point use this slot. Its storage follows the Thread allocation.
    pub(crate) initial: AssumeSync<core::cell::UnsafeCell<Option<(axhal::uspace::UserContext, usize)>>>,
    /// Per-thread profiling state (zero-sized when `profile` feature is disabled).
    #[allow(dead_code)]
    pub(crate) profile: crate::profile::ThreadProfileState,
    // One read can be in flight per thread. A second reader may already
    // be queued on the same pipe before this thread gets its next turn.
    pub(crate) pipe_transfer: AtomicUsize,
}

#[derive(Clone)]
pub(crate) struct ThreadExitWatch {
    pub exited: Arc<AtomicBool>,
    pub event: Arc<PollSet>,
}

type ThreadAllocation = Box<core::mem::MaybeUninit<Thread>>;
type RetiredThread = (ThreadAllocation, Option<starry_signal::api::SignalSlot>);

struct ThreadPool {
    slots: [Option<RetiredThread>; 32],
    len: usize,
}

impl ThreadPool {
    fn take(&mut self) -> Option<RetiredThread> {
        self.len = self.len.checked_sub(1)?;
        self.slots[self.len].take()
    }

    fn put(&mut self, item: RetiredThread) -> Option<RetiredThread> {
        if self.len == self.slots.len() { return Some(item); }
        self.slots[self.len] = Some(item);
        self.len += 1;
        None
    }
}

static THREAD_SLOTS: SpinNoIrq<ThreadPool> = SpinNoIrq::new(ThreadPool {
    slots: [const { None }; 32],
    len: 0,
});

/// A pointer-sized task extension. Only empty storage can outlive a task.
pub(crate) struct ThreadSlot(Option<ThreadAllocation>);

impl Deref for ThreadSlot {
    type Target = Thread;
    fn deref(&self) -> &Thread {
        // SAFETY: allocate() writes the complete Thread before publishing the slot.
        unsafe { self.0.as_ref().unwrap().assume_init_ref() }
    }
}

impl Drop for ThreadSlot {
    fn drop(&mut self) {
        let mut slot = self.0.take().unwrap();
        // SAFETY: the slot is initialized and exclusively owned. Keep a
        // single signal handle while dropping the whole Thread in place.
        // In particular, no process or file table is retained by the pool.
        let signal = unsafe {
            let signal = slot.assume_init_ref().signal.clone();
            slot.assume_init_drop();
            signal
        };
        let empty = ThreadSignalManager::retire(signal);
        let overflow = THREAD_SLOTS.lock().put((slot, empty));
        drop(overflow);
    }
}

impl Thread {
    /// Create a new [`Thread`].
    pub(crate) fn allocate(
        tid: u32,
        proc_data: Arc<ProcessData>,
        files: SharedFileTable,
        credentials: Credentials,
        vfork: Option<Arc<VforkDone>>,
    ) -> ThreadSlot {
        let cached = THREAD_SLOTS.lock().take();
        if cached.is_some() { crate::profile::thread_reused(); }
        let (mut slot, signals) = cached.unwrap_or_else(|| (Box::<Thread>::new_uninit(), None));
        slot.write(Thread {
            signal: ThreadSignalManager::new_in(tid, proc_data.signal.clone(), signals),
            proc_data,
            file_table: RwLock::new(files),
            vfork,
            credentials: RwLock::new(credentials),
            clear_child_tid: AtomicUsize::new(0),
            robust_list_head: AtomicUsize::new(0),
            time: AssumeSync(RefCell::new(TimeManager::new())),
            exit: AtomicBool::new(false),
            timer_state: AtomicU8::new(TimerState::Kernel as u8),
            timers_armed: AtomicBool::new(false),
            real_timer_armed: AtomicBool::new(false),
            oom_score_adj: AtomicI32::new(200),
            accessing_user_memory: AtomicBool::new(false),
            pipe_word: AtomicU64::new(0),
            pipe_len: AtomicU8::new(0),
            exit_watch: SpinNoIrq::new(None),
            pool_eligible: AtomicBool::new(false),
            park_state: AtomicU8::new(0),
            initial: AssumeSync(core::cell::UnsafeCell::new(None)),
            profile: crate::profile::ThreadProfileState::new(),
            pipe_transfer: AtomicUsize::new(0),
        });
        ThreadSlot(Some(slot))
    }

    #[inline(always)]
    pub(crate) fn deliver_pipe_bytes(&self, bytes: [u8; 8], len: u8) {
        self.pipe_word.store(u64::from_ne_bytes(bytes), Ordering::Relaxed);
        let order = if axtask::SINGLE_CPU { Ordering::Relaxed } else { Ordering::Release };
        self.pipe_len.store(len, order);
    }

    #[inline(always)]
    pub(crate) fn take_pipe_bytes(&self) -> Option<([u8; 8], usize)> {
        let order = if axtask::SINGLE_CPU { Ordering::Relaxed } else { Ordering::Acquire };
        let len = self.pipe_len.load(order);
        if len == 0 {
            return None;
        }
        let bytes = self.pipe_word.load(Ordering::Relaxed).to_ne_bytes();
        // Only this thread can enroll its next read.
        self.pipe_len.store(0, Ordering::Relaxed);
        Some((bytes, usize::from(len)))
    }

    pub(crate) fn vfork_active(&self) -> bool {
        self.vfork.as_ref().is_some_and(|v| !v.finished.load(Ordering::Relaxed))
    }

    pub(crate) fn complete_vfork(&self) {
        if let Some(v) = &self.vfork {
            v.complete();
        }
    }

    pub fn unshare_files(&self) {
        let mut handle = self.file_table.write();
        if Arc::strong_count(&handle) > 1 {
            let private = handle.read().clone();
            *handle = Arc::new(RwLock::new(private));
        }
    }

    /// Get the clear child tid field.
    pub fn clear_child_tid(&self) -> usize {
        self.clear_child_tid.load(Ordering::Relaxed)
    }

    /// Set the clear child tid field.
    pub fn set_clear_child_tid(&self, clear_child_tid: usize) {
        self.clear_child_tid
            .store(clear_child_tid, Ordering::Relaxed);
    }

    /// Get the robust list head.
    pub fn robust_list_head(&self) -> usize {
        self.robust_list_head.load(Ordering::SeqCst)
    }

    /// Set the robust list head.
    pub fn set_robust_list_head(&self, robust_list_head: usize) {
        self.robust_list_head
            .store(robust_list_head, Ordering::SeqCst);
    }

    /// Get the oom score adjustment value.
    pub fn oom_score_adj(&self) -> i32 {
        self.oom_score_adj.load(Ordering::SeqCst)
    }

    /// Set the oom score adjustment value.
    pub fn set_oom_score_adj(&self, value: i32) {
        self.oom_score_adj.store(value, Ordering::SeqCst);
    }

    /// Check if the thread is ready to exit.
    #[inline(always)]
    pub fn pending_exit(&self) -> bool {
        self.exit.load(Ordering::Relaxed)
    }

    pub(crate) fn watch_exit(&self) -> ThreadExitWatch {
        self.exit_watch
            .lock()
            .get_or_insert_with(|| ThreadExitWatch {
                exited: Arc::new(AtomicBool::new(self.pending_exit())),
                event: Arc::default(),
            })
            .clone()
    }

    /// Serialize first pidfd creation with exit, and publish the flag before
    /// waking pollers. No callback runs while the watch lock is held.
    /// Returns `true` if a pidfd watcher existed.
    pub fn set_exit(&self) -> bool {
        let watch = {
            let mut slot = self.exit_watch.lock();
            if let Some(watch) = slot.as_ref() {
                watch.exited.store(true, Ordering::Release);
            }
            self.exit.store(true, Ordering::Release);
            slot.take()
        };
        if let Some(watch) = watch {
            watch.event.wake();
            true
        } else {
            false
        }
    }

    #[inline(always)]
    pub(crate) fn clear_exit_for_reuse(&self) {
        self.exit.store(false, Ordering::Relaxed);
        self.pool_eligible.store(false, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn has_vfork(&self) -> bool {
        self.vfork.is_some()
    }

    /// Check if the thread is accessing user memory.
    #[inline(always)]
    pub fn is_accessing_user_memory(&self) -> bool {
        self.accessing_user_memory.load(Ordering::Relaxed)
    }

    /// Set the accessing user memory flag.
    #[inline(always)]
    pub fn set_accessing_user_memory(&self, accessing: bool) {
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        self.accessing_user_memory
            .store(accessing, Ordering::Relaxed);
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}

#[repr(C)]
struct SigmaskFast {
    valid: usize,
    blocked_ptr: usize,
    pending_ptr: usize,
    process_pending_ptr: usize,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
unsafe extern "C" {
    static mut AXCPU_SIGMASK_FAST: SigmaskFast;
}

#[inline(always)]
fn arm_sigmask_fast(thr: &Thread) {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if axtask::SINGLE_CPU {
        let (blocked_ptr, pending_ptr, process_pending_ptr) = thr.signal.blocked_and_pending_ptrs();
        unsafe {
            let sm = &raw mut AXCPU_SIGMASK_FAST;
            core::ptr::write_volatile(&raw mut (*sm).blocked_ptr, blocked_ptr as usize);
            core::ptr::write_volatile(&raw mut (*sm).pending_ptr, pending_ptr as usize);
            core::ptr::write_volatile(
                &raw mut (*sm).process_pending_ptr, process_pending_ptr as usize,
            );
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release);
            core::ptr::write_volatile(&raw mut (*sm).valid, 1);
        }
    }
}

#[inline(always)]
fn disarm_sigmask_fast() {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if axtask::SINGLE_CPU {
        unsafe {
            core::ptr::write_volatile(&raw mut AXCPU_SIGMASK_FAST.valid, 0);
        }
    }
}

#[extern_trait]
impl TaskExt for ThreadSlot {
    fn on_switch_to(&self, next: &Self) {
        crate::profile::on_task_leave(self);
        if !Arc::ptr_eq(&self.proc_data, &next.proc_data) {
            // Both user tasks own a scope. Replace it directly without
            // passing through the global scope or querying either key twice.
            unsafe { ActiveScope::set(&next.proc_data.scope) };
        }
        arm_sigmask_fast(next);
        crate::profile::on_task_enter(next);
    }

    fn on_enter(&self) {
        // The running thread owns ProcessData. Its scope is immutable after fork.
        unsafe { ActiveScope::set(&self.proc_data.scope) };
        arm_sigmask_fast(self);
        crate::profile::on_task_enter(self);
    }

    fn on_leave(&self) {
        crate::profile::on_task_leave(self);
        disarm_sigmask_fast();
        ActiveScope::set_global();
    }
}

/// Helper trait to access the thread from a task.
pub trait AsThread {
    /// Try to get the thread from the task.
    fn try_as_thread(&self) -> Option<&Thread>;

    /// Get the thread from the task, panicking if it is a kernel task.
    fn as_thread(&self) -> &Thread {
        self.try_as_thread().expect("kernel task")
    }
}

impl AsThread for TaskInner {
    fn try_as_thread(&self) -> Option<&Thread> {
        self.task_ext()
            .map(|ext| &**ext.downcast_ref::<ThreadSlot>())
    }
}

/// CLONE_VM shares the break and private futex namespace along with the
/// page tables. File eviction listeners retain a weak reference to the
/// original address space, even when an exec installs another one.
pub(crate) struct ProcessMemory {
    pub aspace: Arc<Mutex<AddrSpace>>,
    pub futex_table: Arc<FutexTable>,
    heap_top: AtomicUsize,
}

impl ProcessMemory {
    pub(crate) fn new(aspace: Arc<Mutex<AddrSpace>>, heap_top: usize) -> Arc<Self> {
        Arc::new(Self {
            aspace,
            futex_table: Arc::default(),
            heap_top: AtomicUsize::new(heap_top),
        })
    }

    pub(crate) fn get_heap_top(&self) -> usize {
        self.heap_top.load(Ordering::Acquire)
    }

    pub(crate) fn set_heap_top(&self, top: usize) {
        self.heap_top.store(top, Ordering::Release);
    }
}

/// Immutable metadata for a single successful exec. Fork shares a
/// snapshot. Installing the next image never mutates the parent or
/// exposes a path from one image paired with arguments from another.
pub(crate) struct ExecInfo {
    pub(crate) path: String,
    pub(crate) args: Vec<String>,
}

/// [`Process`]-shared data.
pub struct ProcessData {
    /// The process.
    pub proc: Arc<Process>,
    /// Executable metadata shared until the next successful exec.
    pub(crate) image: RwLock<Arc<ExecInfo>>,
    /// Take a snapshot before any blocking operation.
    pub(crate) memory: RwLock<Arc<ProcessMemory>>,
    /// The resource scope
    pub scope: Scope,

    /// The resource limits
    pub rlim: RwLock<Rlimits>,

    /// The child exit wait event
    pub child_exit_event: PollSet,
    // Only the currently enrolled pipe writer may publish to this mailbox.
    pipe_word: AtomicU64,
    pipe_len: AtomicU8,

    /// Shared by process pidfds, which can outlive ProcessData.
    exit_event: SpinNoIrq<Option<Arc<PollSet>>>,
    /// The exit signal of the thread
    pub exit_signal: Option<Signo>,

    /// The process signal manager
    pub signal: Arc<ProcessSignalManager>,

    /// The default mask for file permissions.
    umask: AtomicU32,
}

impl ProcessData {
    /// Create a new [`ProcessData`].
    pub(crate) fn new(
        proc: Arc<Process>,
        image: Arc<ExecInfo>,
        memory: Arc<ProcessMemory>,
        signal_actions: Arc<SpinNoIrq<SignalActions>>,
        exit_signal: Option<Signo>,
    ) -> Arc<Self> {
        Arc::new(Self {
            proc,
            image: RwLock::new(image),
            memory: RwLock::new(memory),
            scope: Scope::new(),

            rlim: RwLock::default(),

            child_exit_event: PollSet::new(),
            pipe_word: AtomicU64::new(0),
            pipe_len: AtomicU8::new(0),
            exit_event: SpinNoIrq::new(None),
            exit_signal,

            signal: Arc::new(ProcessSignalManager::new(
                signal_actions,
                crate::config::SIGNAL_TRAMPOLINE,
            )),

            umask: AtomicU32::new(0o022),
        })
    }

    /// Ordinary fork/exit never needs a separately allocated pidfd event.
    pub(crate) fn watch_exit(&self) -> Arc<PollSet> {
        self.exit_event
            .lock()
            .get_or_insert_with(Arc::default)
            .clone()
    }

    fn notify_pidfds(&self) {
        // Process::exit has already published the zombie flag. A pidfd
        // opened after this snapshot observes that flag in poll(). Do not
        // run a waker while holding the event-slot lock.
        let event = self.exit_event.lock().clone();
        if let Some(event) = event {
            event.wake();
        }
    }

    #[inline]
    pub(crate) fn memory(&self) -> Arc<ProcessMemory> {
        self.memory.read().clone()
    }

    /// Linux manual: A "clone" child is one which delivers no signal, or a
    /// signal other than SIGCHLD to its parent upon termination.
    pub fn is_clone_child(&self) -> bool {
        self.exit_signal != Some(Signo::SIGCHLD)
    }

    /// Get the umask.
    pub fn umask(&self) -> u32 {
        self.umask.load(Ordering::SeqCst)
    }

    /// Set the umask.
    pub fn set_umask(&self, umask: u32) {
        self.umask.store(umask, Ordering::SeqCst);
    }

    /// Set the umask and return the old value.
    pub fn replace_umask(&self, umask: u32) -> u32 {
        self.umask.swap(umask, Ordering::SeqCst)
    }
}
