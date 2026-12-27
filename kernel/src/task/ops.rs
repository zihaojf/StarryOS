use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{ffi::c_long, sync::atomic::Ordering};

use axerrno::{AxError, AxResult};
use axtask::{AxTaskRef, TaskInner, WeakAxTaskRef, current};
use bytemuck::AnyBitPattern;
use hashbrown::HashMap;
use kspin::SpinNoPreempt;
use linux_raw_sys::general::ROBUST_LIST_LIMIT;
use spin::Lazy;
use starry_process::{Pid, ProcessGroup, Session};
use starry_signal::{SignalInfo, Signo};
use starry_vm::{VmMutPtr, VmPtr};
use weak_map::WeakMap;

use super::{
    AsThread, FutexKey, ITimerType, ProcessData, Thread, TimerState, arm_real_timer, futex_table_for,
    has_shared_futex_tables, send_signal_process_inner, send_signal_thread_inner,
    send_signal_to_thread,
};

// New TIDs are allocated sequentially. Avoid hashing and tombstone
// churn while the live IDs fit in the direct slots. Compare the full
// ID on every access and keep collisions in the ordinary hash table.
struct TaskDirectory {
    slots: [Option<(Pid, WeakAxTaskRef)>; 256],
    overflow: Option<HashMap<Pid, WeakAxTaskRef>>,
}

impl TaskDirectory {
    #[inline]
    fn insert(&mut self, tid: Pid, weak: WeakAxTaskRef) {
        let slot = &mut self.slots[tid as u8 as usize];
        if slot.as_ref().is_some_and(|(key, _)| *key == tid)
            || (slot.is_none()
                && !self.overflow.as_ref().is_some_and(|map| map.contains_key(&tid)))
        {
            *slot = Some((tid, weak));
        } else {
            self.overflow.get_or_insert_with(HashMap::new).insert(tid, weak);
        }
    }

    fn get(&self, tid: &Pid) -> Option<&WeakAxTaskRef> {
        match &self.slots[*tid as u8 as usize] {
            Some((key, task)) if key == tid => Some(task),
            _ => self.overflow.as_ref()?.get(tid),
        }
    }

    #[inline]
    fn remove(&mut self, tid: &Pid) {
        let slot = &mut self.slots[*tid as u8 as usize];
        if slot.as_ref().is_some_and(|(key, _)| key == tid) {
            *slot = None;
        } else if let Some(map) = self.overflow.as_mut() {
            map.remove(tid);
        }
    }

    fn values(&self) -> impl Iterator<Item = &WeakAxTaskRef> {
        self.slots.iter().flatten().map(|(_, w)| w)
            .chain(self.overflow.iter().flat_map(|map| map.values()))
    }

    fn cleanup(&mut self) {
        for slot in &mut self.slots {
            if slot.as_ref().is_some_and(|(_, w)| w.strong_count() == 0) {
                *slot = None;
            }
        }
        if let Some(map) = self.overflow.as_mut() {
            map.retain(|_, w| w.strong_count() > 0);
        }
    }
}

static TASK_TABLE: SpinNoPreempt<TaskDirectory> = SpinNoPreempt::new(TaskDirectory {
    slots: [const { None }; 256],
    overflow: None,
});

static PROCESS_TABLE: SpinNoPreempt<WeakMap<Pid, Weak<ProcessData>>> =
    SpinNoPreempt::new(WeakMap::new());

static PROCESS_GROUP_TABLE: SpinNoPreempt<WeakMap<Pid, Weak<ProcessGroup>>> =
    SpinNoPreempt::new(WeakMap::new());

static SESSION_TABLE: SpinNoPreempt<WeakMap<Pid, Weak<Session>>> =
    SpinNoPreempt::new(WeakMap::new());

/// Cleanup expired entries in the task tables.
///
/// This function is intended to be used during memory leak analysis to remove
/// possible noise caused by expired entries in the [`WeakMap`].
pub fn cleanup_task_tables() {
    TASK_TABLE.lock().cleanup();
    PROCESS_TABLE.lock().cleanup();
    PROCESS_GROUP_TABLE.lock().cleanup();
    SESSION_TABLE.lock().cleanup();
}

/// Register a newly spawned thread in `TASK_TABLE` when its process, group,
/// and session are already registered and live.
pub fn add_thread_to_table(task: &AxTaskRef) {
    let tid = task.id().as_u64() as Pid;
    TASK_TABLE.lock().insert(tid, task.weak_ref());
}

/// Add the task, the thread and possibly its process, process group and session
/// to the corresponding tables.
pub fn add_task_to_table(task: &AxTaskRef) {
    let tid = task.id().as_u64() as Pid;

    let mut task_table = TASK_TABLE.lock();
    task_table.insert(tid, task.weak_ref());

    let proc_data = &task.as_thread().proc_data;
    let proc = &proc_data.proc;
    let pid = proc.pid();
    let mut proc_table = PROCESS_TABLE.lock();
    if proc_table.contains_key(&pid) {
        return;
    }
    proc_table.insert(pid, proc_data);

    let pg = proc.group();
    let mut pg_table = PROCESS_GROUP_TABLE.lock();
    if pg_table.contains_key(&pg.pgid()) {
        return;
    }
    pg_table.insert(pg.pgid(), &pg);

    let session = pg.session();
    let mut session_table = SESSION_TABLE.lock();
    if session_table.contains_key(&session.sid()) {
        return;
    }
    session_table.insert(session.sid(), &session);
}

/// Lists all tasks.
pub fn tasks() -> Vec<AxTaskRef> {
    TASK_TABLE
        .lock()
        .values()
        .filter_map(Weak::upgrade)
        .collect()
}

/// Finds the task with the given TID.
pub fn get_task(tid: Pid) -> AxResult<AxTaskRef> {
    if tid == 0 {
        return Ok(current().clone());
    }
    TASK_TABLE
        .lock()
        .get(&tid)
        .and_then(Weak::upgrade)
        .ok_or(AxError::NoSuchProcess)
}

/// Lists all processes.
pub fn processes() -> Vec<Arc<ProcessData>> {
    PROCESS_TABLE.lock().values().collect()
}

/// Finds the process with the given PID.
pub fn get_process_data(pid: Pid) -> AxResult<Arc<ProcessData>> {
    if pid == 0 {
        return Ok(current().as_thread().proc_data.clone());
    }
    PROCESS_TABLE.lock().get(&pid).ok_or(AxError::NoSuchProcess)
}

/// Finds the process group with the given PGID.
pub fn get_process_group(pgid: Pid) -> AxResult<Arc<ProcessGroup>> {
    PROCESS_GROUP_TABLE
        .lock()
        .get(&pgid)
        .ok_or(AxError::NoSuchProcess)
}

/// Finds the session with the given SID.
pub fn get_session(sid: Pid) -> AxResult<Arc<Session>> {
    SESSION_TABLE.lock().get(&sid).ok_or(AxError::NoSuchProcess)
}

/// Poll the timer
pub fn poll_timer(task: &TaskInner) {
    let Some(thr) = task.try_as_thread() else {
        return;
    };
    charge_elapsed(task, thr);
}

fn charge_elapsed(task: &TaskInner, thr: &Thread) {
    let Ok(mut time) = thr.time.try_borrow_mut() else {
        // reentrant borrow, likely IRQ
        return;
    };
    let state = TimerState::from_u8(thr.timer_state.load(Ordering::Relaxed));
    let armed = thr.timers_armed.load(Ordering::Relaxed)
        || thr.real_timer_armed.load(Ordering::Relaxed);
    let fired = time.poll_with_state(state, armed);
    if fired == 0 {
        return;
    }
    let remaining = time.real_remaining();
    thr.timers_armed.store(time.any_cpu_armed(), Ordering::Relaxed);
    thr.real_timer_armed.store(time.real_armed(), Ordering::Relaxed);
    drop(time);
    if fired & (1 << ITimerType::Real as u8) != 0 {
        arm_real_timer(task, remaining, false);
    }
    for ty in [ITimerType::Virtual, ITimerType::Prof, ITimerType::Real] {
        if fired & (1 << ty as u8) != 0 {
            send_signal_thread_inner(task, thr, SignalInfo::new_kernel(ty.signo()));
        }
    }
}

/// Returns up-to-date `(utime, stime)` for a thread, syncing the current
/// thread's elapsed time on demand.
pub fn thread_cpu_time(thr: &Thread) -> (axhal::time::TimeValue, axhal::time::TimeValue) {
    let curr = axtask::current();
    if curr
        .try_as_thread()
        .is_some_and(|cur_thr| core::ptr::eq(cur_thr, thr))
    {
        poll_timer(&curr);
    }
    thr.time.borrow().output()
}

/// Close the previous interval even if no interval timer is armed.
#[inline(never)]
pub(crate) fn account_timer_state(task: &TaskInner, thr: &Thread, state: TimerState) {
    charge_elapsed(task, thr);
    thr.timer_state.store(state as u8, Ordering::Relaxed);
}

/// Sets the timer state.
#[inline(always)]
pub fn set_timer_state(task: &TaskInner, thr: &Thread, state: TimerState) {
    if thr.timers_armed.load(Ordering::Relaxed) {
        account_timer_state(task, thr, state);
    }
}

#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern)]
pub struct RobustList {
    pub next: *mut RobustList,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern)]
pub struct RobustListHead {
    pub list: RobustList,
    pub futex_offset: c_long,
    pub list_op_pending: *mut RobustList,
}

fn handle_futex_death(entry: *mut RobustList, offset: i64) -> AxResult<()> {
    let address = (entry as u64)
        .checked_add_signed(offset)
        .ok_or(AxError::InvalidInput)?;
    let address: usize = address.try_into().map_err(|_| AxError::InvalidInput)?;
    let key = FutexKey::new_current(address);

    let futex_table = futex_table_for(&key);

    let Some(futex) = futex_table.get(&key) else {
        return Ok(());
    };
    futex.owner_dead.store(true, Ordering::SeqCst);
    futex.wq.wake(1, u32::MAX);
    Ok(())
}

pub fn exit_robust_list(head: *const RobustListHead) -> AxResult<()> {
    // Reference: https://elixir.bootlin.com/linux/v6.13.6/source/kernel/futex/core.c#L777

    let mut limit = ROBUST_LIST_LIMIT;

    let end_ptr = unsafe { &raw const (*head).list };
    let head = head.vm_read()?;
    let mut entry = head.list.next;
    let offset = head.futex_offset;
    let pending = head.list_op_pending;

    while !core::ptr::eq(entry, end_ptr) {
        let next_entry = entry.vm_read()?.next;
        if entry != pending {
            handle_futex_death(entry, offset)?;
        }
        entry = next_entry;

        limit -= 1;
        if limit == 0 {
            return Err(AxError::FilesystemLoop);
        }
        axtask::yield_now();
    }

    Ok(())
}

/// Store a clone TID in one aligned user word. On a COW or missing
/// page the fault-capable copy retains the original best-effort semantics.
#[inline]
pub(crate) fn store_clone_tid(ptr: *mut Pid, tid: Pid) {
    if !ptr.is_aligned() || !crate::mm::try_write_resident(ptr.cast(), &tid.to_ne_bytes()) {
        ptr.vm_write(tid).ok();
    }
}

/// A worker with no owned robust locks can publish its exit and notify
/// the joiner under one short guard. Never retry after publishing zero.
#[inline]
fn try_finish_resident_join(thr: &Thread) -> bool {
    let tid = thr.clear_child_tid() as *mut u32;
    if !axtask::SINGLE_CPU || tid.is_null() || !tid.is_aligned() || thr.is_accessing_user_memory() {
        return false;
    }
    let guard = kernel_guard::NoPreemptIrqSave::new();
    if has_shared_futex_tables() {
        return false;
    }
    let head = thr.robust_list_head() as *const RobustListHead;
    if !head.is_null() {
        let mut raw = [0u8; size_of::<RobustListHead>()];
        if !head.is_aligned() || !crate::mm::read_resident_words(head.cast(), &mut raw, &guard) {
            return false;
        }
        // Compare user addresses only. A pending operation, a nonempty
        // list or a malformed header must keep the regular traversal.
        let snapshot: RobustListHead = bytemuck::pod_read_unaligned(&raw);
        if snapshot.list.next.addr() != head.addr() || !snapshot.list_op_pending.is_null() {
            return false;
        }
    }
    if !crate::mm::write_resident_top_level(tid.cast(), &0u32.to_ne_bytes(), &guard) {
        return false;
    }
    // The joiner may reuse the user stack after this point. Only use
    // the saved address, with the same private wake as FUTEX_WAKE.
    // SAFETY: the UP guard spans this lookup and the nonblocking wake.
    let memory = unsafe { thr.proc_data.memory.read_irq_off(&guard) };
    memory.futex_table.wake_irq_off(tid.addr(), 1, &guard);
    true
}

#[inline(never)]
fn finish_thread_user_state(thr: &Thread) {
    let head = thr.robust_list_head() as *const RobustListHead;
    if !head.is_null()
        && let Err(err) = exit_robust_list(head)
    {
        warn!("exit robust list failed: {err:?}");
    }

    // The joiner may recycle the entire user stack as soon as it sees
    // the cleared tid. Finish reading the robust list before that handoff.
    let clear_child_tid = thr.clear_child_tid() as *mut u32;
    if !clear_child_tid.is_null() && clear_child_tid.vm_write(0).is_ok() {
        let addr = clear_child_tid as usize;
        if !has_shared_futex_tables() {
            if let Some(futex) = thr.proc_data.memory().futex_table.get_addr(addr) {
                futex.wq.wake(1, u32::MAX);
            }
        } else {
            let key = FutexKey::new_current(addr);
            let table = futex_table_for(&key);
            if let Some(futex) = table.get(&key) {
                futex.wq.wake(1, u32::MAX);
            }
        }
    }
}

pub fn do_exit(exit_code: i32, group_exit: bool) {
    let curr = current();
    do_exit_current(&curr, curr.as_thread(), exit_code, group_exit);
}

// Reuse the live references supplied by the syscall dispatch loop. A task's
// TID cannot be renewed until after it has returned and entered the pool.
pub(crate) fn do_exit_current(
    curr: &axtask::CurrentTask, thr: &Thread, exit_code: i32, group_exit: bool,
) {
    info!("{} exit with code: {}", curr.id_name(), exit_code);

    if !try_finish_resident_join(thr) {
        finish_thread_user_state(thr);
    }

    // Announcing exit lets waiters close the last descriptor or expect
    // pipe EOF immediately. Drop our file-table reference before notifying
    // them, even if task/stack reclamation is deferred for RT sleepers.
    // CLONE_FILES peers retain their own references. Destructors must run
    // outside the handle guard (they may wake another task).
    let detached = {
        static EMPTY_FILES: Lazy<crate::file::SharedFileTable> = Lazy::new(Default::default);
        let mut handle = thr.file_table.write();
        (Arc::strong_count(&*handle) == 1)
            .then(|| core::mem::replace(&mut *handle, EMPTY_FILES.clone()))
    };
    if let Some(files) = detached {
        crate::file::FileTable::close_on_exit(files);
    }

    let process = &thr.proc_data.proc;
    let tid = curr.id().as_u64() as Pid;
    let was_last_thread = process.exit_thread(tid, exit_code);
    if was_last_thread || group_exit {
        finish_process_exit(thr, was_last_thread, group_exit);
    }
    let had_watch = thr.set_exit();
    thr.complete_vfork();
    TASK_TABLE.lock().remove(&tid);
    if axtask::SINGLE_CPU
        && !group_exit
        && !was_last_thread
        && !had_watch
        && !thr.has_vfork()
        && !process.is_group_exited()
    {
        let shared_files = Arc::strong_count(&*thr.file_table.read()) > 1;
        if shared_files {
            thr.pool_eligible.store(true, Ordering::Relaxed);
        }
    }
}

// Keep parent notification and sibling teardown out of the stack frame of
// ordinary workers. All notifications still precede task-table removal.
#[inline(never)]
fn finish_process_exit(thr: &Thread, was_last_thread: bool, group_exit: bool) {
    let process = &thr.proc_data.proc;
    if was_last_thread {
        super::drain_worker_pool_for_proc(&thr.proc_data);
        process.exit();
        // Deliver the signal and wake waiters on the same parent snapshot.
        if let Some(parent) = process.parent()
            && let Ok(data) = get_process_data(parent.pid())
        {
            if let Some(signo) = thr.proc_data.exit_signal {
                send_signal_process_inner(&data, SignalInfo::new_kernel(signo));
            }
            data.child_exit_event.wake();
        }
        thr.proc_data.notify_pidfds();

        crate::syscall::detach_process_shm(process.pid());
    }

    if group_exit && was_last_thread {
        // exit_thread already checked membership under the group lock.
        // Publish group exit without a second snapshot of the empty set.
        process.group_exit();
    } else if group_exit && !process.is_group_exited() {
        process.group_exit();
        let sig = SignalInfo::new_kernel(Signo::SIGKILL);
        for tid in process.threads() {
            let _ = send_signal_to_thread(None, tid, Some(sig.clone()));
        }
    }
}
