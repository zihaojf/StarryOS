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
    /// Only a thread pidfd needs exit state that outlives the task.
    exit_watch: SpinNoIrq<Option<ThreadExitWatch>>,
    /// Per-thread profiling state (zero-sized when `profile` feature is disabled).
    #[allow(dead_code)]
    pub(crate) profile: crate::profile::ThreadProfileState,
}

#[derive(Clone)]
pub(crate) struct ThreadExitWatch {
    pub exited: Arc<AtomicBool>,
    pub event: Arc<PollSet>,
}

type ThreadAllocation = Box<core::mem::MaybeUninit<Thread>>;
static THREAD_SLOTS: SpinNoIrq<[Option<ThreadAllocation>; 32]> = SpinNoIrq::new([const { None }; 32]);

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
        // Drop files, process, signals, timer and pidfd state outside the pool.
        unsafe { slot.assume_init_drop() };
        let mut slots = THREAD_SLOTS.lock();
        if let Some(free) = slots.iter_mut().find(|s| s.is_none()) {
            *free = Some(slot);
        }
    }
}

impl Thread {
    /// Create a new [`Thread`].
    pub(crate) fn allocate(
        tid: u32,
        proc_data: Arc<ProcessData>,
        files: SharedFileTable,
        credentials: Credentials,
    ) -> ThreadSlot {
        let cached = THREAD_SLOTS.lock().iter_mut().find_map(Option::take);
        if cached.is_some() { crate::profile::thread_reused(); }
        let mut slot = cached.unwrap_or_else(Box::<Thread>::new_uninit);
        slot.write(Thread {
            signal: ThreadSignalManager::new(tid, proc_data.signal.clone()),
            proc_data,
            file_table: RwLock::new(files),
            credentials: RwLock::new(credentials),
            clear_child_tid: AtomicUsize::new(0),
            robust_list_head: AtomicUsize::new(0),
            time: AssumeSync(RefCell::new(TimeManager::new())),
            exit: AtomicBool::new(false),
            timer_state: AtomicU8::new(TimerState::Kernel as u8),
            timers_armed: AtomicBool::new(false),
            oom_score_adj: AtomicI32::new(200),
            accessing_user_memory: AtomicBool::new(false),
            pipe_word: AtomicU64::new(0),
            pipe_len: AtomicU8::new(0),
            exit_watch: SpinNoIrq::new(None),
            profile: crate::profile::ThreadProfileState::new(),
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
    pub fn set_exit(&self) {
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
        }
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

#[extern_trait]
impl TaskExt for ThreadSlot {
    fn on_switch_to(&self, next: &Self) {
        crate::profile::on_task_leave(self);
        if !Arc::ptr_eq(&self.proc_data, &next.proc_data) {
            // Both user tasks own a scope. Replace it directly without
            // passing through the global scope or querying either key twice.
            unsafe { ActiveScope::set(&next.proc_data.scope) };
        }
        crate::profile::on_task_enter(next);
    }

    fn on_enter(&self) {
        // The running thread owns ProcessData. Its scope is immutable after fork.
        unsafe { ActiveScope::set(&self.proc_data.scope) };
        crate::profile::on_task_enter(self);
    }

    fn on_leave(&self) {
        crate::profile::on_task_leave(self);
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

/// [`Process`]-shared data.
pub struct ProcessData {
    /// The process.
    pub proc: Arc<Process>,
    /// The executable path
    pub exe_path: RwLock<String>,
    /// The command line arguments
    pub cmdline: RwLock<Arc<Vec<String>>>,
    /// The virtual memory address space.
    // TODO: scopify
    pub aspace: Arc<Mutex<AddrSpace>>,
    /// The resource scope
    pub scope: Scope,
    /// The user heap top
    heap_top: AtomicUsize,

    /// The resource limits
    pub rlim: RwLock<Rlimits>,

    /// The child exit wait event
    child_exit_event: PollSet,
    // Only the currently enrolled pipe writer may publish to this mailbox.
    pipe_word: AtomicU64,
    pipe_len: AtomicU8,

    /// Self exit event
    pub exit_event: Arc<PollSet>,
    /// The exit signal of the thread
    pub exit_signal: Option<Signo>,

    /// The process signal manager
    pub signal: Arc<ProcessSignalManager>,

    /// The futex table.
    pub(crate) futex_table: Arc<FutexTable>,

    /// The default mask for file permissions.
    umask: AtomicU32,
}

impl ProcessData {
    // PollSet uses a plain spin lock. On one CPU an RT child must not
    // preempt its parent while that parent holds the registration lock.
    // The only waiters here are task wakers from wait4/waitid. Keep
    // interrupts enabled and restore preemption before checking children.
    pub(crate) fn register_child_exit(&self, waker: &core::task::Waker) {
        let _guard = kernel_guard::NoPreempt::new();
        self.child_exit_event.register(waker);
    }

    fn notify_child_exit(&self) {
        let _guard = kernel_guard::NoPreempt::new();
        self.child_exit_event.wake();
    }

    /// Create a new [`ProcessData`].
    pub fn new(
        proc: Arc<Process>,
        exe_path: String,
        cmdline: Arc<Vec<String>>,
        aspace: Arc<Mutex<AddrSpace>>,
        futex_table: Arc<FutexTable>,
        signal_actions: Arc<SpinNoIrq<SignalActions>>,
        exit_signal: Option<Signo>,
    ) -> Arc<Self> {
        Arc::new(Self {
            proc,
            exe_path: RwLock::new(exe_path),
            cmdline: RwLock::new(cmdline),
            aspace,
            scope: Scope::new(),
            heap_top: AtomicUsize::new(crate::config::USER_HEAP_BASE),

            rlim: RwLock::default(),

            child_exit_event: PollSet::new(),
            pipe_word: AtomicU64::new(0),
            pipe_len: AtomicU8::new(0),
            exit_event: Arc::default(),
            exit_signal,

            signal: Arc::new(ProcessSignalManager::new(
                signal_actions,
                crate::config::SIGNAL_TRAMPOLINE,
            )),

            futex_table,

            umask: AtomicU32::new(0o022),
        })
    }

    /// Get the top address of the user heap.
    pub fn get_heap_top(&self) -> usize {
        self.heap_top.load(Ordering::Acquire)
    }

    /// Set the top address of the user heap.
    pub fn set_heap_top(&self, top: usize) {
        self.heap_top.store(top, Ordering::Release)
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
