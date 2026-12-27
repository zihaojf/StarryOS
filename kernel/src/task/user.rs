use alloc::sync::Arc;

use axhal::uspace::{ExceptionKind, ReturnReason, UserContext};
use axtask::TaskInner;
use starry_process::Pid;
use starry_signal::{SignalInfo, Signo};
use starry_vm::VmPtr;

use super::{
    AsThread, TimerState, check_signals, raise_signal_fatal, set_timer_state,
};
use crate::syscall::{FastCall, PendingRead, handle_syscall};
use kernel_guard::NoPreemptIrqSave;

/// Create a new user task.
pub fn new_user_task(name: &str, uctx: UserContext, set_child_tid: usize) -> TaskInner {
    new_user_task_shared(Arc::from(name), uctx, set_child_tid)
}

/// Create a new user task reusing a shared task name handle.
#[inline]
pub fn new_user_task_shared(
    name: Arc<str>,
    uctx: UserContext,
    set_child_tid: usize,
) -> TaskInner {
    TaskInner::new_shared(
        move || {
            let mut uctx = uctx;
            let curr = axtask::current();
            run_user_task(&curr, curr.as_thread(), &mut uctx, set_child_tid);
        },
        name,
        crate::config::KERNEL_STACK_SIZE,
    )
}

impl super::Thread {
    #[inline]
    pub(crate) fn prepare_start(
        &self, ctx: &UserContext, set_child_tid: usize, stack: usize, tls: Option<usize>,
    ) {
        // SAFETY: the clone creator owns the new or parked thread exclusively
        // until publication or wakeup. Copy into its final slot, then adjust
        // only the child's registers before it can run.
        let slot = unsafe { &mut *self.initial.0.get() };
        *slot = Some((*ctx, set_child_tid));
        let child = &mut slot.as_mut().unwrap().0;
        if stack != 0 {
            child.set_sp(stack);
        }
        if let Some(tls) = tls {
            child.set_tls(tls);
        }
        child.set_retval(0);
    }
}

const WORKER_POOL_CAP: usize = 32;

struct WorkerPool {
    slots: [Option<axtask::AxTaskRef>; WORKER_POOL_CAP],
    len: usize,
}

static WORKER_POOL: kspin::SpinNoIrq<WorkerPool> = kspin::SpinNoIrq::new(WorkerPool {
    slots: [const { None }; WORKER_POOL_CAP],
    len: 0,
});

pub(crate) fn drain_worker_pool_for_proc(proc_data: &Arc<super::ProcessData>) {
    if !axtask::SINGLE_CPU {
        return;
    }
    // Skip initialization and destruction of the wake array for an empty pool.
    let mut pool = WORKER_POOL.lock();
    if pool.len == 0 {
        return;
    }
    let mut to_wake: [Option<axtask::AxTaskRef>; WORKER_POOL_CAP] = [const { None }; WORKER_POOL_CAP];
    let mut count = 0;
    let mut i = 0;
    while i < pool.len {
        let match_proc = pool.slots[i]
            .as_ref()
            .is_some_and(|t| Arc::ptr_eq(&t.as_thread().proc_data, proc_data));
        if match_proc {
            pool.len -= 1;
            let last = pool.len;
            let task = pool.slots[i].take();
            if i != last {
                pool.slots[i] = pool.slots[last].take();
            }
            to_wake[count] = task;
            count += 1;
        } else {
            i += 1;
        }
    }
    drop(pool);
    for task in to_wake[..count].iter_mut().filter_map(Option::take) {
        task.as_thread()
            .park_state
            .store(2, core::sync::atomic::Ordering::Release);
        axtask::unblock_owned_task(task);
    }
}

pub(crate) fn take_pooled_worker(parent: &super::Thread) -> Option<axtask::AxTaskRef> {
    if !axtask::SINGLE_CPU {
        return None;
    }
    let guard = NoPreemptIrqSave::new();
    // SAFETY: the same UP guard protects the pool and both file-table
    // handles. This lookup neither sleeps nor calls back into the pool.
    // Only the owned task leaves the guard, never a borrowed table.
    unsafe {
        WORKER_POOL.with_irq_guard(&guard, |pool| {
            let files = parent.file_table.read_irq_off(&guard);
            let i = pool.slots[..pool.len].iter().rposition(|slot| {
                slot.as_ref().is_some_and(|task| {
                    let thr = task.as_thread();
                    Arc::ptr_eq(&thr.proc_data, &parent.proc_data)
                        && Arc::ptr_eq(thr.file_table.read_irq_off(&guard), files)
                })
            })?;
            let task = pool.slots[i].take()?;
            pool.len -= 1;
            let last = pool.len;
            if i != last {
                pool.slots[i] = pool.slots[last].take();
            }
            Some(task)
        })
    }
}

fn try_park_worker(curr: &axtask::CurrentTask, thr: &super::Thread) -> bool {
    if !axtask::SINGLE_CPU {
        return false;
    }
    // One parking attempt per exit. The creator clears eligibility in
    // clear_exit_for_reuse before waking us. A failed park ends this task.
    if !thr.pool_eligible.load(core::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    thr.park_state.store(0, core::sync::atomic::Ordering::Relaxed);
    // SAFETY: this is the running worker at the end of its own user
    // loop. The pool is not already borrowed. The UP guard covers the
    // bounded slot update, which cannot block or call back into the pool.
    let parked = unsafe {
        axtask::park_retiring_worker(curr, |task, guard| {
            WORKER_POOL.with_irq_guard(guard, |pool| {
                let len = pool.len;
                // The last sibling may already have drained this process's slots.
                if len >= WORKER_POOL_CAP || !thr.proc_data.proc.is_group_live() {
                    return false;
                }
                pool.slots[len] = Some(task.clone());
                pool.len = len + 1;
                true
            })
        })
    };
    if !parked {
        return false;
    }
    // Pair with the creator/drainer's Release. Reset only before the
    // next publication to WORKER_POOL, not again on the way out.
    thr.park_state.load(core::sync::atomic::Ordering::Acquire) == 1
}

pub(crate) fn new_clone_task(name: Arc<str>) -> TaskInner {
    fn start() {
        let curr = axtask::current();
        // Reuse renews the task ID and initial context in place. The
        // ThreadSlot stays installed on this task until its entry returns.
        let thr = curr.as_thread();
        loop {
            // SAFETY: exclusively owned by this task between publication and parking.
            let slot = unsafe { (*thr.initial.0.get()).as_mut().unwrap() };
            run_user_task(&curr, thr, &mut slot.0, slot.1);
            // SAFETY: clear before parking so stale context is never observed.
            unsafe { *thr.initial.0.get() = None };
            if !try_park_worker(&curr, thr) {
                break;
            }
        }
    }
    TaskInner::new_shared(start, name, crate::config::KERNEL_STACK_SIZE)
}

#[inline(never)]
fn run_user_task(
    curr: &axtask::CurrentTask,
    thr: &super::Thread,
    uctx: &mut UserContext,
    set_child_tid: usize,
) {
    if let Some(tid) = (set_child_tid as *mut Pid).nullable() {
        super::store_clone_tid(tid, curr.id().as_u64() as Pid);
    }

    info!("Enter user space: ip={:#x}, sp={:#x}", uctx.ip(), uctx.sp());

    #[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
    let mut fast_trap = false;
    #[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
    let mut select_cache: Option<alloc::boxed::Box<crate::syscall::SelectCache>> = None;

    // Each turn resumes on this task's own stack. Its thread extension
    // stays installed until the loop returns, including across exec and
    // blocked reads. A pooled worker starts a fresh loop on reuse.
    axtask::run_user_loop(|completed: Option<(PendingRead, _)>| {
        let mut irq = None;
        if let Some((read, saved)) = completed {
            irq = saved;
            if read.is_pipe() {
                read.complete_pipe(thr, uctx, &mut irq);
                finish_turn(curr, thr, uctx, &mut irq);
            } else if let Some(wait) = complete_socket_wait(curr, thr, uctx, read, &mut irq) {
                return Some(wait);
            }
        }
        while !thr.pending_exit() {
            #[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
            let exit = run_user(curr, thr, uctx, &mut irq, &mut fast_trap, &mut select_cache);
            #[cfg(not(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile"))))]
            let exit = run_user(curr, thr, uctx, &mut irq);
            let (reason, measured, probed) = match exit {
                UserExit::Trap(reason) => (reason, None, false),
                UserExit::Fault(reason, _accounting) => {
                    // The nonblocking attempt refused before committing.
                    // Keep the measurement open across the regular handler.
                    set_timer_state(curr, thr, TimerState::Kernel);
                    drop(irq.take());
                    handle_user_exception(thr, uctx, reason);
                    #[cfg(feature = "profile")]
                    drop(_accounting);
                    return_to_user(curr, thr, uctx);
                    continue;
                }
                UserExit::Retry(accounting) => (ReturnReason::Syscall, Some(accounting), false),
                UserExit::SocketMiss(accounting) => (ReturnReason::Syscall, Some(accounting), true),
                UserExit::Park(read) => {
                    return Some(axtask::UserWait::new_irq_off(read, irq.take().unwrap()));
                }
                UserExit::YieldSocket(socket, accounting) => {
                    PendingRead::yield_socket(socket, accounting, uctx, &mut irq);
                    finish_turn(curr, thr, uctx, &mut irq);
                    continue;
                }
                UserExit::Pending => {
                    // The result was already committed before a peer woke.
                    drop(irq.take());
                    return_to_user(curr, thr, uctx);
                    continue;
                }
            };
            if !probed && thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
                set_timer_state(curr, thr, TimerState::Kernel);
            }
            match reason {
                ReturnReason::Syscall => {
                    let accounting = measured.unwrap_or_else(|| crate::profile::SyscallGuard::enter(uctx.sysno()));
                    if !probed && let Some(guard) = irq.as_ref()
                        && is_fast_irq_off_sysno(uctx.sysno())
                        && !return_pending(curr, thr)
                        && let Some(action) = crate::syscall::try_irq_off(uctx, thr, guard)
                    {
                        crate::profile::record_syscall_entry(true);
                        match action {
                            FastCall::Wait(endpoint) => {
                                let read = PendingRead::new(endpoint, accounting);
                                return Some(axtask::UserWait::new_irq_off(read, irq.take().unwrap()));
                            }
                            FastCall::YieldSocket(socket) => {
                                PendingRead::yield_socket(socket, accounting, uctx, &mut irq);
                                finish_turn(curr, thr, uctx, &mut irq);
                                continue;
                            }
                            FastCall::Done(result) => {
                                crate::syscall::set_result(uctx, result);
                                #[cfg(feature = "profile")]
                                drop(accounting);
                                finish_turn_fast(curr, thr, uctx, &mut irq);
                                continue;
                            }
                            FastCall::DeliverSignal(result) => {
                                crate::syscall::set_result(uctx, result);
                                #[cfg(feature = "profile")]
                                drop(accounting);
                                drop(irq.take());
                                return_to_user(curr, thr, uctx);
                                continue;
                            }
                        }
                    }
                    // Fall back before blocking, resolving faults or
                    // running arbitrary file operations. Count only once.
                    drop(irq.take());
                    axtask::future::poll_rt_preempt();
                    if let Some(wait) = handle_syscall(uctx, accounting) {
                        return Some(wait);
                    }
                }
                ReturnReason::PageFault(addr, flags) => {
                    let _pf_prof = crate::profile::PageFaultGuard::enter();
                    if let Some(guard) = irq.as_ref()
                        && !return_pending(curr, thr)
                        && {
                            let memory = thr.proc_data.memory.read();
                            memory.aspace.try_lock().is_some_and(|mut space| {
                                space.try_fault_irq_off(addr, flags, guard)
                            })
                        }
                    {
                        #[cfg(feature = "profile")]
                        drop(_pf_prof);
                        finish_turn(curr, thr, uctx, &mut irq);
                        continue;
                    }
                    drop(irq.take());
                    handle_user_exception(thr, uctx, reason);
                }
                ReturnReason::Interrupt => drop(irq.take()),
                other => {
                    drop(irq.take());
                    handle_user_exception(thr, uctx, other);
                }
            }
            return_to_user(curr, thr, uctx);
        }
        None
    });
}

#[inline(never)]
fn complete_socket_wait(
    curr: &axtask::CurrentTask,
    thr: &super::Thread,
    uctx: &mut UserContext,
    read: PendingRead,
    irq: &mut Option<NoPreemptIrqSave>,
) -> Option<axtask::UserWait<PendingRead>> {
    let resumed = PendingRead::complete(read, thr, uctx, irq);
    #[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
    if let Some((pin, fd)) = resumed {
        if irq.is_some() && !return_pending(curr, thr) && is_file_table_private(thr) {
            match run_short_socket_session(curr, thr, uctx, irq, pin, fd, true) {
                Ok(()) => {
                    let accounting = crate::profile::SyscallGuard::enter(uctx.sysno());
                    drop(irq.take());
                    axtask::future::poll_rt_preempt();
                    if let Some(wait) = handle_syscall(uctx, accounting) {
                        return Some(wait);
                    }
                    return_to_user(curr, thr, uctx);
                }
                Err(UserExit::Park(next)) => {
                    return Some(axtask::UserWait::new_irq_off(next, irq.take().unwrap()));
                }
                Err(UserExit::YieldSocket(socket, accounting)) => {
                    PendingRead::yield_socket(socket, accounting, uctx, irq);
                }
                Err(UserExit::Pending) => {
                    drop(irq.take());
                    return_to_user(curr, thr, uctx);
                }
                Err(UserExit::Trap(reason)) => {
                    if thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
                        set_timer_state(curr, thr, TimerState::Kernel);
                    }
                    drop(irq.take());
                    if matches!(reason, ReturnReason::Syscall) {
                        let accounting = crate::profile::SyscallGuard::enter(uctx.sysno());
                        axtask::future::poll_rt_preempt();
                        if let Some(wait) = handle_syscall(uctx, accounting) {
                            return Some(wait);
                        }
                    } else if !matches!(reason, ReturnReason::Interrupt) {
                        handle_user_exception(thr, uctx, reason);
                    }
                    return_to_user(curr, thr, uctx);
                }
                Err(UserExit::Fault(reason, _accounting)) => {
                    set_timer_state(curr, thr, TimerState::Kernel);
                    drop(irq.take());
                    handle_user_exception(thr, uctx, reason);
                    return_to_user(curr, thr, uctx);
                }
                Err(UserExit::Retry(accounting) | UserExit::SocketMiss(accounting)) => {
                    drop(irq.take());
                    axtask::future::poll_rt_preempt();
                    if let Some(wait) = handle_syscall(uctx, accounting) {
                        return Some(wait);
                    }
                    return_to_user(curr, thr, uctx);
                }
            }
            return None;
        }
        drop(pin);
    }
    #[cfg(not(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile"))))]
    let _ = (curr, resumed);
    finish_turn(curr, thr, uctx, irq);
    None
}

#[inline(always)]
fn is_fast_irq_off_sysno(nr: usize) -> bool {
    use syscalls::Sysno;
    const fn bit(s: Sysno) -> u64 { 1u64 << ((s as usize) & 63) }
    const W0: u64 = bit(Sysno::lseek) | bit(Sysno::read);
    const W1: u64 = bit(Sysno::write)
        | bit(Sysno::futex) | bit(Sysno::clock_gettime);
    const W2: u64 = bit(Sysno::kill) | bit(Sysno::tkill) | bit(Sysno::tgkill)
        | bit(Sysno::rt_sigprocmask)
        | bit(Sysno::getpid) | bit(Sysno::getppid) | bit(Sysno::gettid);
    const W3: u64 = bit(Sysno::sendto) | bit(Sysno::recvfrom)
        | bit(Sysno::getsockopt) | bit(Sysno::setsockopt);
    const BITMAP: [u64; 4] = [W0, W1, W2, W3];
    nr < 256 && ((BITMAP[nr >> 6] >> (nr & 63)) & 1) != 0
}

#[inline(always)]
fn return_pending(curr: &axtask::CurrentTask, thr: &super::Thread) -> bool {
    curr.user_return_pending()
        || thr.pending_exit()
        || thr.signal.has_signal_work()
}

#[inline(always)]
fn finish_turn_fast(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    irq: &mut Option<NoPreemptIrqSave>,
) {
    // Caller already verified `!return_pending(curr, thr)` before `try_irq_off`
    // with IRQs disabled; only a wakeup-driven `need_resched` or an armed timer
    // can require leaving the IRQ-off loop.
    if curr.user_return_pending() {
        drop(irq.take());
        return_to_user(curr, thr, uctx);
        return;
    }
    if thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
        set_timer_state(curr, thr, TimerState::User);
        if return_pending(curr, thr) {
            set_timer_state(curr, thr, TimerState::Kernel);
            drop(irq.take());
            return_to_user(curr, thr, uctx);
        }
    }
}

#[inline(always)]
fn finish_turn(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    irq: &mut Option<NoPreemptIrqSave>,
) {
    // A wake or a signal may have arrived during a blocked call. The
    // result has already been committed, so never replay that syscall.
    // Keep the common wake off the signal handler's stack frame.
    let can_resume = irq.is_some() && !return_pending(curr, thr);
    if can_resume && !thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
        return;
    }
    finish_turn_slow(curr, thr, uctx, irq, can_resume);
}

#[inline(never)]
fn finish_turn_slow(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    irq: &mut Option<NoPreemptIrqSave>, charge_timer: bool,
) {
    // The trap already charged the user interval before testing eligibility.
    // An armed timer alone does not forbid a bounded operation. Charge the
    // kernel interval here too and recheck for a signal raised by that charge.
    if charge_timer {
        set_timer_state(curr, thr, TimerState::User);
        if !return_pending(curr, thr) {
            return;
        }
        set_timer_state(curr, thr, TimerState::Kernel);
    }
    drop(irq.take());
    return_to_user(curr, thr, uctx);
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(always)]
fn try_unlinkat_irq_off(
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
) -> Option<axerrno::AxResult<isize>> {
    if uctx.arg0() as i32 != linux_raw_sys::general::AT_FDCWD || uctx.arg2() != 0 {
        return None;
    }
    #[cfg(target_arch = "loongarch64")]
    {
        let load = crate::mm::resident_path_reader(uctx.arg1(), guard)?;
        // SAFETY: run_user retains UP IRQ exclusion and the loader only probes
        // resident words. A miss has no side effects and takes the normal path.
        if let Some(result) = unsafe { axfs::FS_CONTEXT.try_recent_unlink(load) } {
            return Some(result.map(|_| 0));
        }
    }
    crate::mm::with_resident_path_words(uctx.arg1() as _, guard, |path, sep| {
        axfs::FS_CONTEXT.try_unlink_sibling_irq_off(path, sep)
    })
    .map(|res| res.map(|_| 0))
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(always)]
fn try_user_query_irq_off(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    guard: &NoPreemptIrqSave,
) -> Result<u8, UserExit> {
    use syscalls::Sysno;
    let nr = uctx.sysno();
    // Stream devices require neither a file position nor a page-cache
    // lookup. Keep short nonblocking operations inside the user loop.
    if (nr == Sysno::read as usize || nr == Sysno::write as usize) && uctx.arg2() <= 64 {
        use crate::file::{DescriptorFile, local_thread_descriptor};
        if return_pending(curr, thr) || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
            return Ok(0);
        }
        // SAFETY: UP with interrupts disabled. Device identity and flags
        // are immutable. A missing destination page takes the normal path.
        let mut waiting = None;
        let mut reader = None;
        let result = unsafe {
            local_thread_descriptor(thr, uctx.arg0() as i32, |entry| {
                if let DescriptorFile::Pipe(pipe) = entry
                    && (1..=8).contains(&uctx.arg2())
                {
                    if nr == Sysno::write as usize {
                        reader = pipe.try_send_waiting_irq_off(uctx.arg1() as _, uctx.arg2(), guard);
                    } else {
                        waiting = pipe.try_park_empty_irq_off(curr, uctx.arg2(), guard);
                    }
                    return None;
                }
                let file = entry.as_file()?;
                if nr == Sysno::write as usize {
                    file.discard(uctx.arg1() as _, uctx.arg2())
                } else {
                    file.read_device(uctx.arg1() as _, uctx.arg2(), guard)
                }
            })
        };
        if let Some(pin) = waiting {
            // Carry the original endpoint to UserWait while the IRQ guard
            // still excludes close/reuse, signals and competing readers.
            crate::profile::record_syscall_entry(true);
            return Err(UserExit::Park(PendingRead::new(
                crate::syscall::ReadEndpoint::Pipe(pin), crate::profile::SyscallGuard::enter(nr),
            )));
        }
        if let Some(task) = reader {
            crate::profile::record_syscall_entry(true);
            let _prof = crate::profile::SyscallGuard::enter(nr);
            let n = uctx.arg2();
            uctx.set_retval(n);
            axtask::handoff_pipe_reader(task, guard);
            return if return_pending(curr, thr) { Err(UserExit::Pending) } else { Ok(2) };
        }
        let Some(Some(done)) = result else { return Ok(0) };
        crate::profile::record_syscall_entry(true);
        let _prof = crate::profile::SyscallGuard::enter(nr);
        crate::syscall::set_result(uctx, done.map(|n| n as isize));
        return Ok(1);
    }
    let val = if nr == Sysno::getppid as usize {
        thr.proc_data.proc.parent_pid().unwrap_or(0) as isize
    } else if nr == Sysno::getpid as usize {
        thr.proc_data.proc.pid() as isize
    } else if nr == Sysno::gettid as usize {
        curr.id().as_u64() as isize
    } else {
        return Ok(0);
    };
    if return_pending(curr, thr)
        || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
    {
        return Ok(0);
    }
    crate::profile::record_syscall_entry(true);
    let _prof = crate::profile::SyscallGuard::enter(nr);
    uctx.set_retval(val as usize);
    Ok(1)
}

enum UserExit {
    Trap(ReturnReason),
    Fault(ReturnReason, crate::profile::PageFaultGuard),
    Retry(crate::profile::SyscallGuard),
    // Already accounted on entry and attempted with the original socket pin.
    SocketMiss(crate::profile::SyscallGuard),
    Pending,
    Park(PendingRead),
    YieldSocket(Arc<crate::file::Socket>, crate::profile::SyscallGuard),
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(always)]
fn is_file_op(nr: usize) -> bool {
    use syscalls::Sysno;
    nr == Sysno::lseek as usize || nr == Sysno::read as usize || nr == Sysno::write as usize
        || nr == Sysno::pread64 as usize || nr == Sysno::pwrite64 as usize
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[repr(C)]
struct SocketBurstCtx<'a> {
    fast_ppid: usize,
    dev_null_fd: usize,
    dev_zero_fd: usize,
    burst_close_fd: usize,
    sigaction_sig: usize,
    sigaction_in: [u64; 3],
    sigaction_out: [u64; 3],
    burst_file_fd: usize,
    ring_ptr: *mut u8,
    ring_room: usize,
    _pad14_15: [usize; 2],
    burst_flags: u64,
    curr: &'a axtask::CurrentTask,
    thr: &'a super::Thread,
    guard: &'a NoPreemptIrqSave,
    uctx: *mut UserContext,
    pin: &'a Arc<crate::file::Socket>,
    fd: i32,
    // Rust-only tail, outside the assembler's fixed prefix. A reservation
    // is consumed on the very next return, while the UP guard is held.
    deferred: core::cell::Cell<crate::syscall::ShortIoResult>,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(always)]
fn is_file_table_private(thr: &super::Thread) -> bool {
    debug_assert!(axtask::SINGLE_CPU && !axhal::asm::irqs_enabled());
    if thr.file_table.writer_count() != 0 {
        return false;
    }
    // SAFETY: UP with IRQs disabled and no active writer on the outer lock.
    Arc::strong_count(unsafe { &*thr.file_table.as_mut_ptr() }) == 1
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
unsafe extern "C" fn socket_burst_dispatch(
    a0: usize, _a1: usize, a2: usize, _a3: usize, _a4: usize, _a5: usize, nr: usize, ctx_ptr: usize,
) -> axhal::uspace::FastSyscallRet {
    use crate::syscall::ShortIoResult;
    use syscalls::Sysno;
    let miss = axhal::uspace::FastSyscallRet { retval: 0, handled: 0 };
    let ctx = unsafe { &mut *(ctx_ptr as *mut SocketBurstCtx<'_>) };
    if ctx.burst_flags & (4 | 8) != 0
        || return_pending(ctx.curr, ctx.thr)
        || ctx.thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
    {
        return miss;
    }
    if a0 as i32 != ctx.fd
        || (nr != Sysno::sendto as usize && nr != Sysno::recvfrom as usize)
        || !(1..memory_addr::PAGE_SIZE_4K).contains(&a2)
    {
        return miss;
    }
    let uctx = unsafe { &*ctx.uctx };
    match crate::syscall::short_socket_io(ctx.pin, uctx, ctx.guard) {
        ShortIoResult::Done(val) => axhal::uspace::FastSyscallRet { retval: val as usize, handled: 1 },
        res @ (ShortIoResult::Park | ShortIoResult::Yield(_)) => {
            ctx.deferred.set(res);
            miss
        }
        ShortIoResult::Miss => miss,
    }
}

/// Keep one socket pin across consecutive trap returns on a single CPU,
/// including across both TCP ShortReader parks and UDP wildcard yields.
/// No table borrow, user buffer or queue lock crosses a return or yield.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(never)]
fn run_socket_calls(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    irq: &mut Option<NoPreemptIrqSave>,
) -> Result<(), UserExit> {
    let fd = uctx.arg0() as i32;
    // Charge every transition even inside a burst. A timer may raise a
    // signal on either edge. Only return to userspace with no pending work.
    set_timer_state(curr, thr, TimerState::Kernel);
    let Some(pin) = crate::syscall::pin_socket(uctx, irq.as_ref().unwrap()) else {
        return Err(UserExit::SocketMiss(crate::profile::SyscallGuard::enter(uctx.sysno())));
    };
    run_short_socket_session(curr, thr, uctx, irq, pin, fd, false)
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(never)]
fn run_short_socket_session(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    irq: &mut Option<NoPreemptIrqSave>, pin: Arc<crate::file::Socket>, fd: i32,
    mut skip_first: bool,
) -> Result<(), UserExit> {
    use crate::syscall::ShortIoResult;
    use syscalls::Sysno;
    loop {
        if !skip_first {
            let guard = irq.as_ref().unwrap();
            let accounting = crate::profile::SyscallGuard::enter(uctx.sysno());
            if return_pending(curr, thr) {
                return Err(UserExit::SocketMiss(accounting));
            }
            match crate::syscall::short_socket_io(&pin, uctx, guard) {
                ShortIoResult::Done(val) => {
                    crate::profile::record_syscall_entry(true);
                    uctx.set_retval(val as usize);
                }
                ShortIoResult::Park => {
                    crate::profile::record_syscall_entry(true);
                    return Err(UserExit::Park(PendingRead::new_socket(pin, accounting)));
                }
                ShortIoResult::Yield(flags) => {
                    crate::profile::record_syscall_entry(true);
                    drop(irq.take());
                    axtask::yield_now();
                    *irq = Some(NoPreemptIrqSave::new());
                    if !PendingRead::finish_short_yield(&pin, flags, uctx, irq)
                        || return_pending(curr, thr)
                        || !is_file_table_private(thr)
                    {
                        return Err(UserExit::Pending);
                    }
                    if thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
                        set_timer_state(curr, thr, TimerState::User);
                        if return_pending(curr, thr) {
                            set_timer_state(curr, thr, TimerState::Kernel);
                            return Err(UserExit::Pending);
                        }
                    }
                    skip_first = true;
                    continue;
                }
                ShortIoResult::Miss => {
                    return Err(UserExit::SocketMiss(accounting));
                }
            }
            if curr.user_return_pending() { return Err(UserExit::Pending); }
            set_timer_state(curr, thr, TimerState::User);
            if return_pending(curr, thr) {
                set_timer_state(curr, thr, TimerState::Kernel);
                return Err(UserExit::Pending);
            }
        }
        skip_first = false;
        let guard = irq.as_ref().unwrap();
        #[cfg(not(feature = "profile"))]
        let reason = if !thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
            let (r, deferred) = {
                // A callback-only socket never arms a file or ring operation.
                // Both trap entry paths recognize -4 in slot 11. Slot 16 must
                // be zero, including when a caller passes -4 as an argument.
                const CALLBACK_ONLY: usize = usize::MAX - 3;
                let (bfd, ring_ptr, ring_room, bflags, tx_burst, rx_burst) = if uctx.arg2() >= 512 {
                    let tx = if uctx.sysno() == Sysno::sendto as usize {
                        pin.0.try_begin_tx_burst()
                    } else {
                        None
                    };
                    let rx = if uctx.sysno() == Sysno::recvfrom as usize && uctx.arg4() == 0 {
                        pin.0.try_begin_rx_burst()
                    } else {
                        None
                    };
                    if let Some(t) = &tx {
                        let (p, r) = t.buf_and_room();
                        (fd as usize, p, r, 4u64, tx, rx)
                    } else if let Some(rx_b) = &rx {
                        let (p, r) = rx_b.data();
                        (fd as usize, p.cast_mut(), r, 8u64, tx, rx)
                    } else {
                        (CALLBACK_ONLY, core::ptr::null_mut(), 0, 0u64, tx, rx)
                    }
                } else {
                    (CALLBACK_ONLY, core::ptr::null_mut(), 0, 0u64, None, None)
                };
                let mut burst_ctx = SocketBurstCtx {
                    fast_ppid: usize::MAX,
                    dev_null_fd: usize::MAX,
                    dev_zero_fd: usize::MAX,
                    burst_close_fd: usize::MAX,
                    sigaction_sig: 0,
                    sigaction_in: [0; 3],
                    sigaction_out: [0; 3],
                    burst_file_fd: bfd,
                    ring_ptr,
                    ring_room,
                    _pad14_15: [0; 2],
                    burst_flags: bflags,
                    curr,
                    thr,
                    guard,
                    uctx: uctx as *mut UserContext,
                    pin: &pin,
                    fd,
                    deferred: core::cell::Cell::new(ShortIoResult::Miss),
                };
                // SAFETY: the UP guard still excludes kernel preemption.
                let r = unsafe { uctx.run_irq_off_fast(socket_burst_dispatch, (&raw mut burst_ctx) as usize) };
                if let Some(b) = tx_burst {
                    b.commit(ring_room - burst_ctx.ring_room);
                }
                if let Some(b) = rx_burst {
                    b.commit(ring_room - burst_ctx.ring_room);
                }
                (r, burst_ctx.deferred.get())
            };
            match deferred {
                ShortIoResult::Park => {
                    debug_assert!(matches!(r, ReturnReason::Syscall));
                    set_timer_state(curr, thr, TimerState::Kernel);
                    let accounting = crate::profile::SyscallGuard::enter(uctx.sysno());
                    crate::profile::record_syscall_entry(true);
                    return Err(UserExit::Park(PendingRead::new_socket(pin, accounting)));
                }
                ShortIoResult::Yield(flags) => {
                    debug_assert!(matches!(r, ReturnReason::Syscall));
                    set_timer_state(curr, thr, TimerState::Kernel);
                    let _accounting = crate::profile::SyscallGuard::enter(uctx.sysno());
                    crate::profile::record_syscall_entry(true);
                    drop(irq.take());
                    axtask::yield_now();
                    *irq = Some(NoPreemptIrqSave::new());
                    if !PendingRead::finish_short_yield(&pin, flags, uctx, irq)
                        || return_pending(curr, thr)
                        || !is_file_table_private(thr)
                    {
                        return Err(UserExit::Pending);
                    }
                    if thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
                        set_timer_state(curr, thr, TimerState::User);
                        if return_pending(curr, thr) {
                            set_timer_state(curr, thr, TimerState::Kernel);
                            return Err(UserExit::Pending);
                        }
                    }
                    skip_first = true;
                    continue;
                }
                _ => r,
            }
        } else {
            unsafe { uctx.run_irq_off() }
        };
        #[cfg(feature = "profile")]
        let reason = {
            let _user = crate::profile::UserGuard::enter();
            // SAFETY: the UP guard still excludes kernel preemption.
            unsafe { uctx.run_irq_off() }
        };
        if !matches!(reason, ReturnReason::Syscall) { return Err(UserExit::Trap(reason)); }
        let nr = uctx.sysno();
        if uctx.arg0() as i32 != fd
            || (nr != Sysno::sendto as usize && nr != Sysno::recvfrom as usize)
            || !(1..memory_addr::PAGE_SIZE_4K).contains(&uctx.arg2())
        {
            return Ok(());
        }
        set_timer_state(curr, thr, TimerState::Kernel);
    }
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[inline(always)]
fn fast_result(res: axerrno::AxResult<isize>) -> axhal::uspace::FastSyscallRet {
    let val = res.unwrap_or_else(|err| -axerrno::LinuxError::from(err).code() as isize) as usize;
    axhal::uspace::FastSyscallRet { retval: val, handled: 1 }
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[repr(C)]
struct UnlinkBurstCtx<'a> {
    fast_ppid: usize,
    dev_null_fd: usize,
    dev_zero_fd: usize,
    burst_close_fd: usize,
    sigaction_sig: usize,
    sigaction_in: [u64; 3],
    sigaction_out: [u64; 3],
    burst_file_fd: usize,
    flat: axfs::FlatUnlinkView,
    curr: &'a axtask::CurrentTask,
    thr: &'a super::Thread,
    guard: &'a NoPreemptIrqSave,
    burst: *mut axfs::UnlinkBurst<'a>,
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
unsafe extern "C" fn unlink_burst_dispatch(
    a0: usize, a1: usize, a2: usize, _a3: usize, _a4: usize, _a5: usize, nr: usize, ctx_ptr: usize,
) -> axhal::uspace::FastSyscallRet {
    use syscalls::Sysno;
    let miss = axhal::uspace::FastSyscallRet { retval: 0, handled: 0 };
    let ctx = unsafe { &mut *(ctx_ptr as *mut UnlinkBurstCtx<'_>) };
    if ctx.burst_file_fd == usize::MAX - 1 {
        unsafe { (*ctx.burst).commit_flat_asm_view(&ctx.flat) };
        // A handled fallback can resume with the dedicated vector installed.
        // Rust now owns the directory cursor, so exhaust its assembly view.
        ctx.flat.end_slot = ctx.flat.next_slot;
        ctx.burst_file_fd = usize::MAX;
    }
    if nr != Sysno::unlinkat as usize
        || a0 as i32 != linux_raw_sys::general::AT_FDCWD
        || a2 != 0
    {
        return miss;
    }
    let Some(load) = crate::mm::resident_path_reader(a1, ctx.guard) else {
        return miss;
    };
    let Some(res) = (unsafe { (*ctx.burst).try_unlink(load) }) else {
        return miss;
    };
    fast_result(res.map(|_| 0))
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
struct BurstOpen {
    fd: usize,
    id: u32,
    len: u8,
    word: u64,
    hash: u64,
    flags: axfs::FileFlags,
    offset: usize,
    cloexec: bool,
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[repr(C)]
struct CreateBurstCtx<'a> {
    fast_ppid: usize,
    dev_null_fd: usize,
    dev_zero_fd: usize,
    burst_close_fd: usize,
    sigaction_sig: usize,
    sigaction_in: [u64; 3],
    sigaction_out: [u64; 3],
    burst_file_fd: usize,
    flat: axfs::FlatCreateView,
    curr: &'a axtask::CurrentTask,
    thr: &'a super::Thread,
    guard: &'a NoPreemptIrqSave,
    burst: *mut axfs::CreateBurst<'a>,
    active: *mut Option<BurstOpen>,
    zeroes: crate::mm::BurstZeroes,
    free_fd: usize,
    gid: u32,
    umask: u32,
    access: axfs::FileFlags,
    cloexec: bool,
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
unsafe extern "C" fn create_burst_dispatch(
    a0: usize, a1: usize, a2: usize, a3: usize, _a4: usize, _a5: usize, nr: usize, ctx_ptr: usize,
) -> axhal::uspace::FastSyscallRet {
    use linux_raw_sys::general::{AT_FDCWD, O_CLOEXEC, O_CREAT};
    use syscalls::Sysno;
    let miss = axhal::uspace::FastSyscallRet { retval: 0, handled: 0 };
    let ctx = unsafe { &mut *(ctx_ptr as *mut CreateBurstCtx<'_>) };
    // Fast path: write zeroes directly into the uncommitted FlatArena slot
    // without committing, rebuilding BurstOpen, or looking up by inode id.
    if nr == Sysno::write as usize
        && ctx.burst_file_fd == usize::MAX - 2
        && ctx.flat.created != 0
        && ctx.burst_close_fd != usize::MAX
        && a0 == ctx.free_fd
        && ctx.access.contains(axfs::FileFlags::WRITE)
        && (512..=16 * 1024).contains(&a2)
        && !axtask::future::has_realtime_timer()
        && let Some(plan) = (unsafe { ctx.flat.prepare_last_zeroes(a2) })
        && (unsafe { ctx.zeroes.check(a1, a2, ctx.guard) }).is_some()
    {
        unsafe { ctx.flat.commit_last_zeroes(plan) };
        if crate::mm::BurstZeroes::can_asm_zero_scan() {
            ctx.flat.set_zero_fast_view(a1, a2, ctx.zeroes.last_scan_len());
        }
        return axhal::uspace::FastSyscallRet { retval: a2, handled: 1 };
    }
    let active = unsafe { &mut *ctx.active };
    if ctx.burst_file_fd == usize::MAX - 2 && ctx.flat.created != 0 {
        let last = unsafe { (*ctx.burst).commit_flat_create_view(&mut ctx.flat) };
        if ctx.burst_close_fd != usize::MAX
            && let Some((id, len, word, hash, offset)) = last
        {
            *active = Some(BurstOpen {
                fd: ctx.free_fd,
                id,
                len,
                word,
                hash,
                flags: ctx.access,
                offset,
                cloexec: ctx.cloexec,
            });
        }
    }
    if ctx.burst_close_fd == usize::MAX {
        *active = None;
    }
    if nr == Sysno::close as usize {
        if let Some(open) = active.as_ref()
            && a0 == open.fd
        {
            *active = None;
            ctx.burst_close_fd = usize::MAX;
            return axhal::uspace::FastSyscallRet { retval: 0, handled: 1 };
        }
        return miss;
    }
    if nr == Sysno::openat as usize {
        if ctx.burst_file_fd == usize::MAX - 2 {
            // No more assembly appends once Rust can alter the arena.
            ctx.flat.quota = 0;
            ctx.burst_file_fd = usize::MAX;
        }
        let flags = a2 as u32;
        if active.is_some()
            || a0 as i32 != AT_FDCWD
            || flags & O_CREAT == 0
            || axtask::future::has_realtime_timer()
        {
            return miss;
        }
        let Some(access) = crate::syscall::simple_create_access(flags) else {
            return miss;
        };
        let Some(load) = crate::mm::resident_path_reader(a1, ctx.guard) else {
            return miss;
        };
        let mode = (a3 as u32 & !ctx.umask) & 0o7777;
        let Some((id, len, word, hash)) = (unsafe { (*ctx.burst).try_stage(load, mode, ctx.gid) })
        else {
            return miss;
        };
        *active = Some(BurstOpen {
            fd: ctx.free_fd,
            id,
            len,
            word,
            hash,
            flags: access,
            offset: 0,
            cloexec: flags & O_CLOEXEC != 0,
        });
        ctx.burst_close_fd = ctx.free_fd;
        return axhal::uspace::FastSyscallRet { retval: ctx.free_fd, handled: 1 };
    }
    if nr == Sysno::write as usize {
        let Some(open) = active.as_mut() else { return miss };
        if a0 != open.fd
            || !open.flags.contains(axfs::FileFlags::WRITE)
            || a2 < 512
            || a2 > (16 * 1024usize).saturating_sub(open.offset)
            || axtask::future::has_realtime_timer()
        {
            return miss;
        }
        // SAFETY: a fault (including a write to a COW zero page), IRQ or
        // unrelated syscall ends this UP burst before it can change a PTE.
        let Some(n) = (unsafe { ctx.zeroes.check(a1, a2, ctx.guard) })
        else {
            return miss;
        };
        if !unsafe { (*ctx.burst).try_append_zeroes(open.id, open.offset, n) } {
            return miss;
        }
        open.offset += n;
        return axhal::uspace::FastSyscallRet { retval: n, handled: 1 };
    }
    miss
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[inline(never)]
fn run_create_calls(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    guard: &NoPreemptIrqSave,
) -> Option<UserExit> {
    use linux_raw_sys::general::{AT_FDCWD, O_CLOEXEC, O_CREAT, RLIMIT_NOFILE};
    let flags = uctx.arg2() as u32;
    if flags & O_CREAT == 0
        || uctx.arg0() as i32 != AT_FDCWD
        || !axtask::SINGLE_CPU
        || axtask::future::has_realtime_timer()
        || !crate::file::Ephemeral::has_free_slot()
    {
        return None;
    }
    let access = crate::syscall::simple_create_access(flags)?;
    let gid = {
        let cred = unsafe { thr.credentials.read_irq_off(guard) };
        if cred.uid.effective != 0 { return None; }
        cred.gid.effective
    };
    let umask = thr.proc_data.umask();
    let limit = unsafe { thr.proc_data.rlim.read_irq_off(guard) }[RLIMIT_NOFILE].current as usize;
    let free_fd = unsafe {
        crate::file::with_local_files_mut(thr, guard, |table| table.peek_next_free(limit))
    }?;
    let load = crate::mm::resident_path_reader(uctx.arg1(), guard)?;
    axfs::FS_CONTEXT.with_recent_unlink(|pin| {
        let mut burst = unsafe { pin.try_begin_create_burst()? };
        let mode = (uctx.arg3() as u32 & !umask) & 0o7777;
        let (id, len, word, hash) = unsafe { burst.try_stage(load, mode, gid)? };
        crate::syscall::set_result(uctx, Ok(free_fd as isize));
        let cloexec = flags & O_CLOEXEC != 0;
        let mut active = Some(BurstOpen {
            fd: free_fd,
            id,
            len,
            word,
            hash,
            flags: access,
            offset: 0,
            cloexec,
        });
        let (bfd, flat) = match burst.flat_create_view(gid, umask, free_fd, flags) {
            Some(v) => (usize::MAX - 2, v),
            None => (usize::MAX, axfs::FlatCreateView::EMPTY),
        };
        let mut burst_ctx = CreateBurstCtx {
            fast_ppid: usize::MAX,
            dev_null_fd: usize::MAX,
            dev_zero_fd: usize::MAX,
            burst_close_fd: free_fd,
            sigaction_sig: 0,
            sigaction_in: [0; 3],
            sigaction_out: [0; 3],
            burst_file_fd: bfd,
            flat,
            curr,
            thr,
            guard,
            burst: &raw mut burst,
            active: &raw mut active,
            zeroes: crate::mm::BurstZeroes::default(),
            free_fd,
            gid,
            umask,
            access,
            cloexec,
        };
        // SAFETY: UP guard remains live; `active` is materialized before `burst` drops.
        let reason = unsafe {
            uctx.run_irq_off_fast(create_burst_dispatch, (&raw mut burst_ctx) as usize)
        };
        if burst_ctx.burst_file_fd == usize::MAX - 2 && burst_ctx.flat.created != 0 {
            let last = burst.commit_flat_create_view(&mut burst_ctx.flat);
            if burst_ctx.burst_close_fd != usize::MAX
                && let Some((id, len, word, hash, offset)) = last
            {
                active = Some(BurstOpen {
                    fd: free_fd,
                    id,
                    len,
                    word,
                    hash,
                    flags: access,
                    offset,
                    cloexec,
                });
            }
        }
        if burst_ctx.burst_close_fd == usize::MAX {
            active = None;
        }
        if let Some(open) = active.take() {
            let parent_loc = burst.parent_location();
            let name = axfs_ng_vfs::FileName::from_short(open.len, open.word, open.hash);
            let handle = crate::file::Ephemeral::from_burst_irq_off(
                parent_loc,
                name,
                open.id,
                open.flags,
                open.offset,
                |generation| burst.attach_creator(open.id, generation),
            );
            let installed = unsafe {
                crate::file::with_local_files_mut(thr, guard, |table| {
                    table.try_install_next_with(limit, || {
                        Some(crate::file::FileDescriptor {
                            inner: crate::file::DescriptorFile::Ephemeral(handle),
                            cloexec: open.cloexec,
                        })
                    })
                })
            };
            debug_assert_eq!(installed, Some(open.fd));
        }
        drop(burst);
        Some(UserExit::Trap(reason))
    }).flatten()
}

// Keep the aligned image separate from the fast context. Only its active
// prefix is exposed, selected once when the snapshot is taken.
#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[repr(C, align(8))]
struct StatStorage([u8; core::mem::size_of::<linux_raw_sys::general::statx>()]);

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[repr(C)]
struct FastSyscallCtx<'a> {
    fast_ppid: usize,
    dev_null_fd: usize,
    dev_zero_fd: usize,
    burst_close_fd: usize,
    sigaction_sig: usize,
    sigaction_in: [u64; 3],
    sigaction_out: [u64; 3],
    burst_file_fd: usize,
    curr: &'a axtask::CurrentTask,
    thr: &'a super::Thread,
    guard: &'a NoPreemptIrqSave,
    uctx: *mut UserContext,
    fstat_fd: i32,
    fstat_image: Option<&'a StatStorage>,
    select_cache: *mut crate::syscall::SelectCache,
}

// A live descriptor snapshot can answer repeated metadata requests without
// passing through the full dispatch tree. Other syscall classes retain the
// same handler and its write restrictions while the snapshot is live.
#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
unsafe extern "C" fn fast_fstat_dispatch<const LEN: usize>(
    a0: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize, nr: usize, ctx_ptr: usize,
) -> axhal::uspace::FastSyscallRet {
    use syscalls::Sysno;
    if nr != Sysno::fstat as usize
        && nr != Sysno::statx as usize
        && nr != linux_raw_sys::general::__NR_newfstatat as usize
    {
        // SAFETY: both handlers share the same context and IRQ-off lifetime.
        return unsafe { fast_syscall_dispatch(a0, a1, a2, a3, a4, a5, nr, ctx_ptr) };
    }
    let ctx = unsafe { &*(ctx_ptr as *const FastSyscallCtx<'_>) };
    if !return_pending(ctx.curr, ctx.thr)
        && !ctx.thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
        && let Some(image) = ctx.fstat_image
        && let Some(res) = crate::syscall::try_write_cached_fstat(
            nr, a0, a1, a2, a3, a4, ctx.fstat_fd, &image.0[..LEN], ctx.guard,
        )
    {
        return fast_result(res);
    }
    axhal::uspace::FastSyscallRet { retval: 0, handled: 0 }
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
unsafe extern "C" fn fast_syscall_dispatch(
    a0: usize, a1: usize, a2: usize, a3: usize, _a4: usize, _a5: usize, nr: usize, ctx_ptr: usize,
) -> axhal::uspace::FastSyscallRet {
    use syscalls::Sysno;
    let miss = axhal::uspace::FastSyscallRet { retval: 0, handled: 0 };
    let ctx = unsafe { &*(ctx_ptr as *const FastSyscallCtx<'_>) };
    if return_pending(ctx.curr, ctx.thr)
        || ctx.thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
    {
        return miss;
    }
    if nr == Sysno::pselect6 as usize {
        if ctx.select_cache.is_null() {
            return miss;
        }
        let uctx = unsafe { &mut *ctx.uctx };
        let cache = unsafe { &mut *ctx.select_cache };
        if let Some(res) = crate::syscall::try_pselect6_cached_irq_off(uctx, ctx.thr, ctx.guard, cache) {
            return fast_result(res);
        }
        return miss;
    }
    if nr == Sysno::getppid as usize {
        return axhal::uspace::FastSyscallRet {
            retval: ctx.thr.proc_data.proc.parent_pid().unwrap_or(0) as usize,
            handled: 1,
        };
    }
    if nr == Sysno::getpid as usize {
        return axhal::uspace::FastSyscallRet {
            retval: ctx.thr.proc_data.proc.pid() as usize,
            handled: 1,
        };
    }
    if nr == Sysno::gettid as usize {
        return axhal::uspace::FastSyscallRet {
            retval: ctx.curr.id().as_u64() as usize,
            handled: 1,
        };
    }
    if nr == Sysno::close as usize {
        if let Some(res) = unsafe {
            crate::file::try_close_irq_off(ctx.thr, a0 as i32, ctx.guard, None)
        } {
            return fast_result(res);
        }
        return miss;
    }
    if nr == Sysno::clock_gettime as usize {
        if let Some(res) = crate::syscall::try_clock_gettime_irq_off(a0 as u32, a1, ctx.guard) {
            return fast_result(res);
        }
        return miss;
    }
    if nr == Sysno::write as usize || nr == Sysno::read as usize {
        if a2 <= 64 {
            let done = unsafe {
                crate::file::local_descriptor(a0 as i32, |entry| {
                    let file = entry.as_file()?;
                    if nr == Sysno::write as usize {
                        file.discard(a1 as _, a2)
                    } else {
                        file.read_device(a1 as _, a2, ctx.guard)
                    }
                })
            };
            if let Some(Some(res)) = done {
                return fast_result(res.map(|n| n as isize));
            }
        }
        let uctx = unsafe { &mut *ctx.uctx };
        if ((nr == Sysno::write as usize && (65..=16 * 1024).contains(&a2) && ctx.fstat_fd < 0)
            || (nr == Sysno::read as usize && (65..=memory_addr::PAGE_SIZE_4K).contains(&a2)))
            && let Some(res) = crate::syscall::try_complete_irq_off(uctx, ctx.thr, ctx.guard)
        {
            return fast_result(res);
        }
        if let Some(res) = crate::syscall::try_socket_nonblock_irq_off(uctx, ctx.guard) {
            return fast_result(res);
        }
        return miss;
    }
    if nr == Sysno::sendto as usize || nr == Sysno::recvfrom as usize {
        let uctx = unsafe { &*ctx.uctx };
        if let Some(res) = crate::syscall::try_socket_nonblock_irq_off(uctx, ctx.guard) {
            return fast_result(res);
        }
        return miss;
    }
    if nr == Sysno::pread64 as usize
        || (nr == Sysno::pwrite64 as usize && ctx.fstat_fd < 0)
        || nr == Sysno::lseek as usize
        || nr == Sysno::readv as usize
        || (nr == Sysno::writev as usize && ctx.fstat_fd < 0)
    {
        let uctx = unsafe { &mut *ctx.uctx };
        if let Some(res) = crate::syscall::try_complete_irq_off(uctx, ctx.thr, ctx.guard) {
            return fast_result(res);
        }
        return miss;
    }
    if nr == Sysno::rt_sigaction as usize {
        if ctx.sigaction_sig != 0 {
            let in_b: [u8; 24] = unsafe { core::mem::transmute(ctx.sigaction_in) };
            let out_b: [u8; 24] = unsafe { core::mem::transmute(ctx.sigaction_out) };
            if let Some(res) = crate::syscall::try_cached_rt_sigaction_irq_off(
                a0, a1, a2, a3, ctx.sigaction_sig as u32, &in_b, &out_b, ctx.guard,
            ) {
                return fast_result(res);
            }
            return miss;
        }
        let uctx = unsafe { &*ctx.uctx };
        if let Some(res) = crate::syscall::try_rt_sigaction_irq_off(uctx, ctx.thr, ctx.guard) {
            return fast_result(res);
        }
        return miss;
    }
    if nr == Sysno::fstat as usize
        || nr == Sysno::statx as usize
        || nr == linux_raw_sys::general::__NR_newfstatat as usize
    {
        let uctx = unsafe { &*ctx.uctx };
        if let Some(res) = crate::syscall::try_fstat_irq_off(uctx, ctx.guard) {
            return fast_result(res);
        }
        return miss;
    }
    if nr == Sysno::rt_sigprocmask as usize && a2 & 7 == 0 {
        let uctx = unsafe { &*ctx.uctx };
        if let Some(res) = crate::syscall::try_rt_sigprocmask_irq_off(uctx, ctx.thr, ctx.guard) {
            return fast_result(res);
        }
        return miss;
    }
    if nr == Sysno::pselect6 as usize {
        let uctx = unsafe { &mut *ctx.uctx };
        if let Some(res) = crate::syscall::try_complete_irq_off(uctx, ctx.thr, ctx.guard) {
            return fast_result(res);
        }
        return miss;
    }
    miss
}

/// Only immutable directory references cross a user return. Any other
/// syscall, interrupt or missed proof ends the burst before normal handling.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(never)]
fn run_unlink_calls(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    guard: &NoPreemptIrqSave,
) -> Result<(), UserExit> {
    use syscalls::Sysno;
    enum Step {
        Switched,
        Done,
        Exit(UserExit),
    }
    let mut skip_first_unlink = false;
    loop {
        let Some(step) = axfs::FS_CONTEXT.with_recent_unlink(|pin| {
            let mut switched = skip_first_unlink;
            skip_first_unlink = false;
            loop {
                if !switched {
                    if return_pending(curr, thr) || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
                        return Step::Exit(UserExit::Trap(ReturnReason::Syscall));
                    }
                    if uctx.arg0() as i32 != linux_raw_sys::general::AT_FDCWD || uctx.arg2() != 0 {
                        return Step::Done;
                    }
                    let Some(mut load) = crate::mm::resident_path_reader(uctx.arg1(), guard) else {
                        return Step::Done;
                    };
                    let accounting = crate::profile::SyscallGuard::enter(uctx.sysno());
                    // SAFETY: only unlinkat runs between probes, on UP under the
                    // same guard. Each user load is resident-only with a fixup.
                    let result = unsafe { pin.try_unlink(&mut load) }.map(|r| r.map(|_| 0));
                    let Some(res) = result else {
                        if let Some(res) = unsafe { axfs::FS_CONTEXT.try_switch_and_unlink(load) } {
                            crate::profile::record_syscall_entry(true);
                            crate::syscall::set_result(uctx, res.map(|_| 0));
                            return Step::Switched;
                        }
                        // A miss has made no edit. Let the normal dispatcher retry
                        // after dropping the pin and IRQ guard, without a second probe.
                        return Step::Exit(UserExit::Retry(accounting));
                    };
                    crate::profile::record_syscall_entry(true);
                    crate::syscall::set_result(uctx, res);
                }
                switched = false;
                #[cfg(not(feature = "profile"))]
                let reason = if let Some(mut burst) = unsafe { pin.try_begin_burst() } {
                    let flat_view = burst.flat_asm_view();
                    let (bfd, flat) = match flat_view {
                        Some(v) => (usize::MAX - 1, v),
                        None => (usize::MAX, axfs::FlatUnlinkView::EMPTY),
                    };
                    let mut burst_ctx = UnlinkBurstCtx {
                        fast_ppid: usize::MAX,
                        dev_null_fd: usize::MAX,
                        dev_zero_fd: usize::MAX,
                        burst_close_fd: usize::MAX,
                        sigaction_sig: 0,
                        sigaction_in: [0; 3],
                        sigaction_out: [0; 3],
                        burst_file_fd: bfd,
                        flat,
                        curr,
                        thr,
                        guard,
                        burst: &raw mut burst,
                    };
                    // SAFETY: the UP guard remains live. Commit any asm counters
                    // before `burst` drops immediately after `run_irq_off_fast`.
                    let r = unsafe { uctx.run_irq_off_fast(unlink_burst_dispatch, (&raw mut burst_ctx) as usize) };
                    if burst_ctx.burst_file_fd == usize::MAX - 1 {
                        burst.commit_flat_asm_view(&burst_ctx.flat);
                    }
                    r
                } else {
                    // SAFETY: the UP guard remains live. No lock crosses entry.
                    unsafe { uctx.run_irq_off() }
                };
                #[cfg(feature = "profile")]
                let reason = {
                    let _prof = crate::profile::UserGuard::enter();
                    // SAFETY: the UP guard remains live. No lock crosses entry.
                    unsafe { uctx.run_irq_off() }
                };
                if !matches!(reason, ReturnReason::Syscall) || uctx.sysno() != Sysno::unlinkat as usize {
                    return Step::Exit(UserExit::Trap(reason));
                }
            }
        }) else {
            return Ok(());
        };
        match step {
            Step::Switched => {
                skip_first_unlink = true;
                continue;
            }
            Step::Done => return Ok(()),
            Step::Exit(e) => return Err(e),
        }
    }
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[repr(C)]
struct WriteProofTracker {
    head: u64,
    period: [u64; 4],
    valid_end: u64,
    active: u64,
    start_off: u64,
}

#[cfg(all(target_arch = "riscv64", not(feature = "profile")))]
fn try_arm_read_skip(
    thr: &super::Thread,
    burst: &axfs::ResidentFileBurst<'_>,
    nr: usize,
    va: usize,
    len: usize,
    off: u64,
) -> (usize, usize, u64, u64) {
    use syscalls::Sysno;
    if (nr != Sysno::read as usize && nr != Sysno::pread64 as usize)
        || len != 1024
        || (off & 1023) != 0
        || (va & 4095) + len > 4096
        || va == 0
        || (va >> 38) != 0
    {
        return (0, 0, 0, 0);
    }
    let Some((valid_start, valid_end)) = burst.repeat_proof_range() else {
        return (0, 0, 0, 0);
    };
    if off < valid_start || off.saturating_add(1024) > valid_end {
        return (0, 0, 0, 0);
    }
    let page_va = memory_addr::VirtAddr::from(va & !4095);
    let mut raw_pte = [0u64; 1];
    let mut ctr = [0usize; 1];
    let armed = {
        let memory = thr.proc_data.memory.read();
        let Some(mut space) = memory.aspace.try_lock() else {
            return (0, 0, 0, 0);
        };
        space.arm_readonly_private_4k(page_va, 1, &mut raw_pte, &mut ctr)
    };
    if armed {
        (va, len, valid_start, valid_end)
    } else {
        (0, 0, 0, 0)
    }
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[repr(C)]
struct FileBurstCtx<'a> {
    fast_ppid: usize,
    dev_null_fd: usize,
    dev_zero_fd: usize,
    burst_close_fd: usize,
    sigaction_sig: usize,
    sigaction_in: [u64; 3],
    sigaction_out: [u64; 3],
    burst_file_fd: usize,
    burst_file_pos: *mut u64,
    burst_file_len: u64,
    burst_pages_ptr: *mut core::mem::MaybeUninit<usize>,
    burst_pages_len: usize,
    burst_file_flags: u64,
    burst_eof_cap: usize,
    burst_rd_skip_va: usize,
    burst_rd_skip_len: usize,
    burst_rd_skip_end: u64,
    burst_rd_skip_start: u64,
    burst_wr_proof_ptr: *mut WriteProofTracker,
    curr: &'a axtask::CurrentTask,
    thr: &'a super::Thread,
    guard: &'a NoPreemptIrqSave,
    uctx: *mut UserContext,
    burst: *mut axfs::ResidentFileBurst<'a>,
    fd: i32,
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
unsafe extern "C" fn file_burst_dispatch(
    a0: usize, _a1: usize, _a2: usize, _a3: usize, _a4: usize, _a5: usize, nr: usize, ctx_ptr: usize,
) -> axhal::uspace::FastSyscallRet {
    use syscalls::Sysno;
    let miss = axhal::uspace::FastSyscallRet { retval: 0, handled: 0 };
    let ctx = unsafe { &mut *(ctx_ptr as *mut FileBurstCtx<'_>) };
    if return_pending(ctx.curr, ctx.thr)
        || ctx.thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
    {
        return miss;
    }
    if a0 as i32 == ctx.fd
        && (is_file_op(nr) || nr == Sysno::readv as usize || nr == Sysno::writev as usize)
    {
        let uctx = unsafe { &*ctx.uctx };
        let burst = unsafe { &mut *ctx.burst };
        if burst.has_eof_window() {
            burst.commit_eof_window(ctx.burst_file_len);
            ctx.burst_eof_cap = ctx.burst_pages_len;
        }
        #[cfg(target_arch = "riscv64")]
        if nr == Sysno::write as usize || nr == Sysno::pwrite64 as usize || nr == Sysno::writev as usize {
            // Even a failed scatter copy can have touched an old block.
            // SAFETY: run_file_calls owns this live stack tracker until
            // dispatch returns. The assembly caller cannot run concurrently.
            unsafe { (*ctx.burst_wr_proof_ptr).active = 0 };
            ctx.burst_rd_skip_end = 0;
        }
        if let Some(n) = crate::syscall::cached_file_burst_io(burst, uctx, ctx.guard) {
            if nr == Sysno::write as usize
                || nr == Sysno::pwrite64 as usize
                || nr == Sysno::writev as usize
            {
                ctx.burst_rd_skip_va = 0;
                ctx.burst_rd_skip_len = 0;
                ctx.burst_rd_skip_end = 0;
                // SAFETY: run_file_calls owns all 256 slots until the burst
                // returns. The assembly caller reads only the published prefix.
                let pages = unsafe {
                    &mut *ctx.burst_pages_ptr.cast::<[core::mem::MaybeUninit<usize>; 256]>()
                };
                let (new_len, new_n) = burst.asm_refresh_tail(pages, ctx.burst_pages_len);
                ctx.burst_file_len = new_len;
                ctx.burst_pages_len = new_n;
                ctx.burst_eof_cap = if nr == Sysno::write as usize || nr == Sysno::pwrite64 as usize {
                    burst.arm_eof_window(pages, new_n)
                } else {
                    new_n
                };
            } else {
                #[cfg(target_arch = "riscv64")]
                if ctx.burst_rd_skip_va == 0
                    && ctx.burst_rd_skip_end != 0
                    && (nr == Sysno::read as usize || nr == Sysno::pread64 as usize)
                {
                    let off = if nr == Sysno::pread64 as usize {
                        uctx.arg3() as u64
                    } else {
                        burst.current_pos().unwrap_or(0).saturating_sub(n as u64)
                    };
                    let (sva, slen, sstart, send) = try_arm_read_skip(ctx.thr, burst, nr, uctx.arg1(), n, off);
                    ctx.burst_rd_skip_va = sva;
                    ctx.burst_rd_skip_len = slen;
                    ctx.burst_rd_skip_start = sstart;
                    ctx.burst_rd_skip_end = if sva != 0 { send } else { 0 };
                }
            }
            return axhal::uspace::FastSyscallRet { retval: n, handled: 1 };
        }
    }
    miss
}

/// Consume consecutive calls on one UP file description. No cursor, page
/// or lock survives re-entry. An interrupt exits before scheduling, and the
/// pin drops before any unrelated syscall (including close and dup) runs.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(never)]
fn run_file_calls(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    guard: &NoPreemptIrqSave, cache: &axfs::ResidentFile<'_>,
) -> Result<(), UserExit> {
    use syscalls::Sysno;
    let fd = uctx.arg0() as i32;
    loop {
        if return_pending(curr, thr) || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
            return Err(UserExit::Trap(ReturnReason::Syscall));
        }
        #[cfg(not(feature = "profile"))]
        if let Some(mut burst) = cache.try_begin_burst() {
            let Some(n) = crate::syscall::cached_file_burst_io(&mut burst, uctx, guard) else {
                drop(burst);
                return Err(UserExit::Retry(crate::profile::SyscallGuard::enter(uctx.sysno())));
            };
            uctx.set_retval(n);
            let mut page_ptrs = [core::mem::MaybeUninit::<usize>::uninit(); 256];
            let (pos_ptr, file_len, pages_len, file_flags) = burst.asm_snapshot(&mut page_ptrs);
            let eof_cap = if uctx.sysno() == Sysno::write as usize
                || uctx.sysno() == Sysno::pwrite64 as usize
            {
                burst.arm_eof_window(&mut page_ptrs, pages_len)
            } else {
                pages_len
            };
            #[cfg(target_arch = "riscv64")]
            let (rd_skip_va, rd_skip_len, rd_skip_start, rd_skip_end) = {
                let nr = uctx.sysno();
                let off = if nr == Sysno::pread64 as usize {
                    uctx.arg3() as u64
                } else {
                    burst.current_pos().unwrap_or(0).saturating_sub(n as u64)
                };
                let armed = try_arm_read_skip(thr, &burst, nr, uctx.arg1(), n, off);
                if armed.0 != 0 {
                    armed
                } else if let Some((s, e)) = burst.repeat_proof_range() {
                    (0, 0, s, e)
                } else {
                    (0, 0, 0, 0)
                }
            };
            #[cfg(not(target_arch = "riscv64"))]
            let (rd_skip_va, rd_skip_len, rd_skip_start, rd_skip_end) = (0usize, 0usize, 0u64, 0u64);
            let mut wr_tracker = WriteProofTracker {
                head: 0,
                period: [0; 4],
                valid_end: 0,
                active: 0,
                start_off: u64::MAX,
            };
            #[cfg(target_arch = "riscv64")]
            let wr_proof_ptr = &raw mut wr_tracker;
            #[cfg(not(target_arch = "riscv64"))]
            let wr_proof_ptr = core::ptr::null_mut();
            let mut burst_ctx = FileBurstCtx {
                fast_ppid: usize::MAX,
                dev_null_fd: usize::MAX,
                dev_zero_fd: usize::MAX,
                burst_close_fd: usize::MAX,
                sigaction_sig: 0,
                sigaction_in: [0; 3],
                sigaction_out: [0; 3],
                burst_file_fd: fd as usize,
                burst_file_pos: pos_ptr,
                burst_file_len: file_len,
                burst_pages_ptr: page_ptrs.as_mut_ptr(),
                burst_pages_len: pages_len,
                burst_file_flags: file_flags,
                burst_eof_cap: eof_cap,
                burst_rd_skip_va: rd_skip_va,
                burst_rd_skip_len: rd_skip_len,
                burst_rd_skip_end: rd_skip_end,
                burst_rd_skip_start: rd_skip_start,
                burst_wr_proof_ptr: wr_proof_ptr,
                curr,
                thr,
                guard,
                uctx: uctx as *mut UserContext,
                burst: &raw mut burst,
                fd,
            };
            // SAFETY: UP guard remains live; `burst` drops immediately after return.
            let reason = unsafe {
                uctx.run_irq_off_fast(file_burst_dispatch, (&raw mut burst_ctx) as usize)
            };
            burst.finish_asm_eof(
                burst_ctx.burst_file_len,
                burst_ctx.burst_file_flags,
                burst_ctx.burst_pages_len,
            );
            #[cfg(target_arch = "riscv64")]
            if wr_tracker.active == 1 && wr_tracker.valid_end.saturating_sub(wr_tracker.start_off) >= 4096 {
                burst.record_repeat_proof(
                    wr_tracker.start_off,
                    wr_tracker.valid_end,
                    wr_tracker.head,
                    wr_tracker.period,
                );
            }
            drop(burst);
            if !matches!(reason, ReturnReason::Syscall) { return Err(UserExit::Trap(reason)); }
            let next_nr = uctx.sysno();
            if uctx.arg0() as i32 != fd
                || (!is_file_op(next_nr)
                    && next_nr != Sysno::readv as usize
                    && next_nr != Sysno::writev as usize)
            {
                return Ok(());
            }
            continue;
        }
        {
            let accounting = crate::profile::SyscallGuard::enter(uctx.sysno());
            let nr = uctx.sysno();
            let n = if nr == Sysno::readv as usize {
                let Some(Ok(n)) = crate::syscall::try_complete_irq_off(uctx, thr, guard) else {
                    return Err(UserExit::Retry(accounting));
                };
                n as usize
            } else {
                let Some(n) = crate::syscall::cached_file_io(cache, uctx, guard) else {
                    return Err(UserExit::Retry(accounting));
                };
                n
            };
            crate::profile::record_syscall_entry(true);
            uctx.set_retval(n);
        }
        let reason = {
            let _user_prof = crate::profile::UserGuard::enter();
            // SAFETY: the same UP guard still excludes scheduling.
            unsafe { uctx.run_irq_off() }
        };
        if !matches!(reason, ReturnReason::Syscall) { return Err(UserExit::Trap(reason)); }
        let next_nr = uctx.sysno();
        if uctx.arg0() as i32 != fd || (!is_file_op(next_nr) && next_nr != Sysno::readv as usize) {
            return Ok(());
        }
    }
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[repr(C)]
struct DirectMemBurstCtx<'a> {
    fast_ppid: usize,
    dev_null_fd: usize,
    dev_zero_fd: usize,
    burst_close_fd: usize,
    sigaction_sig: usize,
    sigaction_in: [u64; 3],
    sigaction_out: [u64; 3],
    burst_file_fd: usize,
    burst_file_pos: *mut u64,
    burst_file_len: u64,
    burst_pages_ptr: *mut core::mem::MaybeUninit<usize>,
    burst_pages_len: usize,
    burst_file_flags: u64,
    curr: &'a axtask::CurrentTask,
    thr: &'a super::Thread,
    guard: &'a NoPreemptIrqSave,
    burst: *mut axfs::DirectMemBurst<'a>,
    fd: i32,
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
unsafe extern "C" fn direct_mem_burst_dispatch(
    a0: usize, a1: usize, a2: usize, _a3: usize, _a4: usize, _a5: usize, nr: usize, ctx_ptr: usize,
) -> axhal::uspace::FastSyscallRet {
    use syscalls::Sysno;
    let miss = axhal::uspace::FastSyscallRet { retval: 0, handled: 0 };
    let ctx = unsafe { &mut *(ctx_ptr as *mut DirectMemBurstCtx<'_>) };
    if return_pending(ctx.curr, ctx.thr)
        || ctx.thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
    {
        return miss;
    }
    if a0 as i32 == ctx.fd
        && (nr == Sysno::read as usize
            || nr == Sysno::write as usize
            || nr == Sysno::writev as usize)
    {
        let burst = unsafe { &mut *ctx.burst };
        if let Some(n) = crate::syscall::direct_mem_burst_io_args(burst, nr, a1, a2, ctx.guard) {
            return axhal::uspace::FastSyscallRet { retval: n, handled: 1 };
        }
    }
    miss
}

/// Bounded consecutive-call fast loop for `DirectMemFile` read/write/short-writev.
/// Holds the inode position and memory-file locks once across consecutive calls
/// and uses `run_irq_off_fast` in Release builds to skip full trap loop re-entry.
#[inline(never)]
fn run_direct_mem_calls(
    curr: &axtask::CurrentTask,
    thr: &super::Thread,
    uctx: &mut UserContext,
    guard: &NoPreemptIrqSave,
    file: &crate::file::File,
) -> Result<(), UserExit> {
    use syscalls::Sysno;
    let fd = uctx.arg0() as i32;
    let mut burst = file.inner().try_begin_direct_mem_burst();
    #[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
    if let Some(mut b) = burst.take() {
        if return_pending(curr, thr)
            || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
        {
            drop(b);
            return Err(UserExit::Trap(ReturnReason::Syscall));
        }
        let Some(n) = crate::syscall::direct_mem_burst_io(&mut b, uctx, guard) else {
            drop(b);
            return Err(UserExit::Retry(crate::profile::SyscallGuard::enter(uctx.sysno())));
        };
        uctx.set_retval(n);
        let mut dm_ctx = DirectMemBurstCtx {
            fast_ppid: usize::MAX,
            dev_null_fd: usize::MAX,
            dev_zero_fd: usize::MAX,
            burst_close_fd: usize::MAX,
            sigaction_sig: 0,
            sigaction_in: [0; 3],
            sigaction_out: [0; 3],
            burst_file_fd: usize::MAX,
            burst_file_pos: core::ptr::null_mut(),
            burst_file_len: 0,
            burst_pages_ptr: core::ptr::null_mut(),
            burst_pages_len: 0,
            burst_file_flags: 0,
            curr,
            thr,
            guard,
            burst: &raw mut b,
            fd,
        };
        // SAFETY: UP guard remains live; `b` drops immediately after return.
        let reason = unsafe {
            uctx.run_irq_off_fast(direct_mem_burst_dispatch, (&raw mut dm_ctx) as usize)
        };
        drop(b);
        if !matches!(reason, ReturnReason::Syscall) {
            return Err(UserExit::Trap(reason));
        }
        let next_nr = uctx.sysno();
        if uctx.arg0() as i32 != fd
            || (next_nr != Sysno::read as usize
                && next_nr != Sysno::write as usize
                && next_nr != Sysno::writev as usize)
        {
            return Ok(());
        }
        return Err(UserExit::Trap(ReturnReason::Syscall));
    }
    let mut remaining = 256usize;
    loop {
        if remaining == 0
            || return_pending(curr, thr)
            || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
        {
            drop(burst);
            return Err(UserExit::Trap(ReturnReason::Syscall));
        }
        remaining -= 1;
        let nr = uctx.sysno();
        let accounting = crate::profile::SyscallGuard::enter(nr);
        let done = if let Some(b) = burst.as_mut() {
            crate::syscall::direct_mem_burst_io(b, uctx, guard)
        } else {
            crate::syscall::direct_mem_file_io(file, uctx, guard)
        };
        let Some(n) = done else {
            drop(burst);
            return Err(UserExit::Retry(accounting));
        };
        crate::profile::record_syscall_entry(true);
        uctx.set_retval(n);
        let reason = {
            let _user_prof = crate::profile::UserGuard::enter();
            // SAFETY: the same UP guard still excludes scheduling and fd mutation.
            unsafe { uctx.run_irq_off() }
        };
        if !matches!(reason, ReturnReason::Syscall) {
            drop(burst);
            return Err(UserExit::Trap(reason));
        }
        let next_nr = uctx.sysno();
        if uctx.arg0() as i32 != fd
            || (next_nr != Sysno::read as usize
                && next_nr != Sysno::write as usize
                && next_nr != Sysno::writev as usize)
        {
            drop(burst);
            return Ok(());
        }
    }
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[inline(never)]
fn run_user_fast_trap(
    curr: &axtask::CurrentTask,
    thr: &super::Thread,
    uctx: &mut UserContext,
    guard: &NoPreemptIrqSave,
    hint_fd: i32,
    select_cache: &mut Option<alloc::boxed::Box<crate::syscall::SelectCache>>,
) -> ReturnReason {
    use syscalls::Sysno;
    let can_fast = !return_pending(curr, thr)
        && !thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed);
    let fast_ppid = if can_fast {
        thr.proc_data.proc.parent_pid().unwrap_or(0) as usize
    } else {
        usize::MAX
    };
    let mut dev_null_fd = usize::MAX;
    let mut dev_zero_fd = usize::MAX;
    let mut fstat_fd: i32 = -1;
    const STAT_SIZE: usize = core::mem::size_of::<linux_raw_sys::general::stat>();
    const STATX_SIZE: usize = core::mem::size_of::<linux_raw_sys::general::statx>();
    let mut fstat_storage;
    let mut fstat_image = None;
    let mut fstat_len = 0;
    let mut sigaction_sig: usize = 0;
    let mut sigaction_in = [0u64; 3];
    let mut sigaction_out = [0u64; 3];
    if can_fast && hint_fd >= 0 {
        let nr = uctx.sysno();
        if nr == Sysno::write as usize || nr == Sysno::read as usize {
            // SAFETY: UP with IRQs disabled; descriptor table cannot mutate
            // while inside `enter_user_fast` (close/dup exits the burst).
            unsafe {
                crate::file::local_descriptor(hint_fd, |entry| {
                    let file = entry.as_file()?;
                    if nr == Sysno::write as usize && file.is_discard_device() {
                        dev_null_fd = hint_fd as usize;
                    } else if nr == Sysno::read as usize && file.is_zero_device() {
                        dev_zero_fd = hint_fd as usize;
                    }
                    Some(())
                });
            }
        } else if nr == Sysno::fstat as usize
            || nr == Sysno::statx as usize
            || nr == linux_raw_sys::general::__NR_newfstatat as usize
        {
            let extended = nr == Sysno::statx as usize;
            fstat_storage = StatStorage([0u8; STATX_SIZE]);
            let expected = if extended { STATX_SIZE } else { STAT_SIZE };
            if let Some(len) = unsafe {
                crate::syscall::snapshot_fstat_irq_off(hint_fd, extended, &mut fstat_storage.0)
            } && len == expected
            {
                fstat_fd = hint_fd;
                fstat_image = Some(&fstat_storage);
                fstat_len = len;
            }
        } else if nr == Sysno::rt_sigaction as usize
            && let Some((in_b, out_b)) = unsafe {
                crate::syscall::snapshot_sigaction_irq_off(thr, hint_fd as u32, uctx.arg1(), guard)
            }
        {
            sigaction_sig = hint_fd as usize;
            sigaction_in = unsafe { core::mem::transmute::<[u8; 24], [u64; 3]>(in_b) };
            sigaction_out = unsafe { core::mem::transmute::<[u8; 24], [u64; 3]>(out_b) };
        }
    }
    let fast_ctx = FastSyscallCtx {
        fast_ppid,
        dev_null_fd,
        dev_zero_fd,
        burst_close_fd: usize::MAX,
        sigaction_sig,
        sigaction_in,
        sigaction_out,
        burst_file_fd: usize::MAX,
        curr,
        thr,
        guard,
        uctx: uctx as *mut UserContext,
        fstat_fd,
        fstat_image,
        select_cache: select_cache
            .as_deref_mut()
            .map_or(core::ptr::null_mut(), |c| c as *mut crate::syscall::SelectCache),
    };
    // A different ABI on a later call still misses in try_write_cached_fstat.
    let dispatch = match fstat_len {
        STAT_SIZE => fast_fstat_dispatch::<STAT_SIZE>,
        STATX_SIZE => fast_fstat_dispatch::<STATX_SIZE>,
        _ => fast_syscall_dispatch,
    };
    // SAFETY: the saved guard covers every entry. A user IRQ is
    // delivered normally and exits this loop before scheduling.
    unsafe { uctx.run_irq_off_fast(dispatch, (&raw const fast_ctx) as usize) }
}

#[inline(always)]
fn run_user(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    irq: &mut Option<NoPreemptIrqSave>,
    #[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
    fast_trap: &mut bool,
    #[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
    select_cache: &mut Option<alloc::boxed::Box<crate::syscall::SelectCache>>,
) -> UserExit {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if axtask::SINGLE_CPU {
        irq.get_or_insert_with(NoPreemptIrqSave::new);
        #[cfg(not(feature = "profile"))]
        let mut fast_fd: i32 = -1;
        // This hint never outlives the current UP return loop. An ordinary
        // trap, signal or blocking operation discards it, as does another clone.
        let mut lone_worker = false;
        loop {
            let guard = irq.as_ref().unwrap();
            #[cfg(not(feature = "profile"))]
            let reason = if *fast_trap {
                *fast_trap = false;
                let fd = fast_fd;
                fast_fd = -1;
                run_user_fast_trap(curr, thr, uctx, guard, fd, select_cache)
            } else {
                // SAFETY: the saved guard covers every entry.
                unsafe { uctx.run_irq_off() }
            };
            #[cfg(feature = "profile")]
            let reason = {
                let _user_prof = crate::profile::UserGuard::enter();
                // SAFETY: the saved guard covers every entry. A user IRQ is
                // delivered normally and exits this loop before scheduling.
                unsafe { uctx.run_irq_off() }
            };
            if !matches!(reason, ReturnReason::Syscall) {
                if let ReturnReason::PageFault(addr, flags) = reason
                    && !thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
                    && !return_pending(curr, thr)
                {
                    let accounting = crate::profile::PageFaultGuard::enter();
                    let done = {
                        // SAFETY: the single-CPU return loop holds its IRQ
                        // and preemption guard through this nonblocking probe.
                        let memory = unsafe { thr.proc_data.memory.read_irq_off(guard) };
                        memory.aspace.try_lock().is_some_and(|mut space| {
                            space.try_fault_irq_off(addr, flags, guard)
                        })
                    };
                    if !done { return UserExit::Fault(reason, accounting); }
                    if return_pending(curr, thr) { return UserExit::Pending; }
                    continue;
                }
                return UserExit::Trap(reason);
            }
            // A clock read has no descriptor lifetime, cannot wake a
            // peer and stores just one timespec. Future RT deadlines do
            // not require a full dispatch. Recheck before resuming.
            if uctx.sysno() == Sysno::clock_gettime as usize
                && (uctx.arg1() & 7) == 0
                && !thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
                && !curr.bounded_return_pending()
                && !thr.pending_exit() && !thr.signal.has_signal_work()
            {
                let accounting = crate::profile::SyscallGuard::enter(uctx.sysno());
                let Some(value) = crate::syscall::try_clock_gettime_irq_off(
                    uctx.arg0() as u32, uctx.arg1(), guard,
                ) else {
                    return UserExit::Retry(accounting);
                };
                crate::profile::record_syscall_entry(true);
                crate::syscall::set_result(uctx, value);
                if curr.bounded_return_pending() || thr.pending_exit() || thr.signal.has_signal_work() {
                    return UserExit::Pending;
                }
                continue;
            }
            if uctx.sysno() == Sysno::sendto as usize || uctx.sysno() == Sysno::recvfrom as usize {
                // A CLONE_FILES peer can replace this fd and unshare before
                // our wait completes. A private table on wake alone cannot
                // prove a pinned endpoint still matches the next syscall.
                // The ordinary path pins the pending operation only.
                if !(1..memory_addr::PAGE_SIZE_4K).contains(&uctx.arg2())
                    || !is_file_table_private(thr)
                {
                    return UserExit::Trap(reason);
                }
                if let Err(exit) = run_socket_calls(curr, thr, uctx, irq) {
                    return exit;
                }
            }
            let guard = irq.as_ref().unwrap();
            // These bounded VM operations do not need descriptor lookup
            // or the suspendable dispatcher. Keep normal timer accounting
            // and the full syscall fallback on a failed probe.
            let nr = uctx.sysno();
            if nr == Sysno::brk as usize || nr == Sysno::mmap as usize
                || nr == Sysno::madvise as usize || nr == Sysno::munmap as usize
                || nr == Sysno::mprotect as usize
            {
                if return_pending(curr, thr)
                    || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
                {
                    return UserExit::Trap(reason);
                }
                let accounting = crate::profile::SyscallGuard::enter(nr);
                let Some(res) = crate::syscall::try_anon_syscall(uctx, &thr.proc_data, guard) else {
                    return UserExit::Retry(accounting);
                };
                crate::profile::record_syscall_entry(true);
                crate::syscall::set_result(uctx, res);
                if return_pending(curr, thr) { return UserExit::Pending; }
                continue;
            }
            if (is_file_op(uctx.sysno()) && (uctx.sysno() == Sysno::lseek as usize || uctx.arg2() > 64))
                || uctx.sysno() == Sysno::readv as usize
                || uctx.sysno() == Sysno::writev as usize
            {
                // SAFETY: the table borrow under UP exclusion only clones
                // an existing Arc. No reference to the table escapes.
                let pin = unsafe {
                    crate::file::local_descriptor(uctx.arg0() as i32, |entry| match entry {
                        crate::file::DescriptorFile::Fs(file) => Some(file.clone()),
                        crate::file::DescriptorFile::Ephemeral(handle) => {
                            handle.try_ready_file_irq_off()
                        }
                        _ => None,
                    })
                }.flatten();
                if let Some(file) = pin {
                    if let Some(cache) = file.inner().resident() {
                        if let Err(exit) = run_file_calls(curr, thr, uctx, guard, &cache) {
                            return exit;
                        }
                    } else if uctx.sysno() != Sysno::lseek as usize
                        && uctx.sysno() != Sysno::readv as usize
                        && file.direct_memory()
                        && let Err(exit) = run_direct_mem_calls(curr, thr, uctx, guard, &file)
                    {
                        return exit;
                    }
                }
            }
            // run_file_calls may have reached a different syscall.
            let nr = uctx.sysno();
            // After a file operation, handle synchronous signal frames before
            // descriptor and process queries. Preserve the pending-event gate
            // before frame access and again after restoring the signal mask.
            if nr == Sysno::rt_sigreturn as usize || nr == Sysno::kill as usize {
                if return_pending(curr, thr)
                    || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
                {
                    return UserExit::Trap(reason);
                }
                let accounting = crate::profile::SyscallGuard::enter(nr);
                if crate::syscall::try_signal_frame_irq_off(uctx, thr, guard).is_none() {
                    return UserExit::Retry(accounting);
                }
                crate::profile::record_syscall_entry(true);
                // Restoring a mask may have unblocked a pending signal.
                if return_pending(curr, thr) { return UserExit::Pending; }
                continue;
            }
            #[cfg(not(feature = "profile"))]
            let prev_arg0 = uctx.arg0() as i32;
            match try_user_query_irq_off(curr, thr, uctx, guard) {
                Ok(1) => {
                    #[cfg(not(feature = "profile"))]
                    {
                        *fast_trap = true;
                        fast_fd = prev_arg0;
                    }
                    continue;
                }
                Ok(2) => continue,
                Ok(_) => {}
                Err(exit) => return exit,
            }

            // Keep synchronous metadata, signal-table and fd-set operations
            // out of the suspendable I/O path. A timer or pending work takes
            // the usual entry/return accounting path with all arguments intact.
            use syscalls::Sysno;
            // The completion dispatcher owns its syscall set. Guard once,
            // then carry the same accounting object to a fallback on a miss.
            if return_pending(curr, thr)
                || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
            {
                return UserExit::Trap(reason);
            }
            if nr == Sysno::rt_sigprocmask as usize {
                let accounting = crate::profile::SyscallGuard::enter(nr);
                // One aligned output word cannot be partially stored across
                // a missing page, even when the two user pointers overlap.
                if uctx.arg2() & 7 == 0
                    && let Some(res) = crate::syscall::try_rt_sigprocmask_irq_off(uctx, thr, guard)
                {
                    crate::profile::record_syscall_entry(true);
                    crate::syscall::set_result(uctx, res);
                    #[cfg(not(feature = "profile"))]
                    {
                        *fast_trap = true;
                    }
                    if return_pending(curr, thr) {
                        return UserExit::Pending;
                    }
                    continue;
                }
                // Bypass the second irq-off probe on a miss, retaining
                // the original trap frame for the fault-capable syscall.
                drop(irq.take());
                return UserExit::Retry(accounting);
            }
            if nr == Sysno::futex as usize {
                let accounting = crate::profile::SyscallGuard::enter(nr);
                // A short-lived worker may finish before its creator needs
                // to enroll. Consume the scheduling hint at most once.
                if core::mem::take(&mut lone_worker)
                    && crate::syscall::is_untimed_futex_wait(uctx)
                    && curr.sched_policy() == axtask::SCHED_OTHER
                    && !axtask::future::has_realtime_timer()
                {
                    drop(irq.take());
                    axtask::yield_now();
                    irq.get_or_insert_with(NoPreemptIrqSave::new);
                    if return_pending(curr, thr)
                        || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
                    {
                        drop(irq.take());
                        return UserExit::Retry(accounting);
                    }
                }
                let guard = irq.as_ref().unwrap();
                let Some(res) = crate::syscall::try_futex_irq_off(uctx, thr, guard) else {
                    // Do not probe twice. Blocking waits, user faults and
                    // shared keys go to the full handler with original args.
                    drop(irq.take());
                    return UserExit::Retry(accounting);
                };
                crate::profile::record_syscall_entry(true);
                crate::syscall::set_result(uctx, res);
                if return_pending(curr, thr) { return UserExit::Pending; }
                continue;
            }
            if nr == Sysno::set_robust_list as usize {
                // Only validates the ABI size and stores the pointer. No user
                // memory access until normal robust-list processing at exit.
                let _accounting = crate::profile::SyscallGuard::enter(nr);
                crate::profile::record_syscall_entry(true);
                let res = crate::syscall::sys_set_robust_list(uctx.arg0() as _, uctx.arg1());
                crate::syscall::set_result(uctx, res);
                continue;
            }
            if nr == Sysno::clone as usize || nr == Sysno::clone3 as usize
                || nr == Sysno::exit as usize
            {
                // Construction and exit may block. Restore IRQs and poll RT
                // preemption before calling the complete syscall handlers.
                let _accounting = crate::profile::SyscallGuard::enter(nr);
                drop(irq.take());
                axtask::future::poll_rt_preempt();
                crate::profile::record_syscall_entry(true);
                let mut give_turn = false;
                lone_worker = false;
                let res = if nr == Sysno::exit as usize {
                    crate::syscall::sys_exit_current(curr, thr, uctx.arg0() as _)
                } else {
                    let child = if nr == Sysno::clone as usize {
                        crate::syscall::sys_clone(
                            uctx, uctx.arg0() as _, uctx.arg1(), uctx.arg2(), uctx.arg3(), uctx.arg4(),
                        )
                    } else {
                        crate::syscall::sys_clone3(uctx, uctx.arg0() as _, uctx.arg1() as _)
                    };
                    child.map(|outcome| {
                        give_turn = outcome.give_turn;
                        lone_worker = outcome.lone_worker;
                        outcome.tid
                    })
                };
                crate::syscall::set_result(uctx, res);
                #[cfg(feature = "profile")]
                drop(_accounting);
                if thr.pending_exit() {
                    return UserExit::Pending;
                }
                irq.get_or_insert_with(NoPreemptIrqSave::new);
                if return_pending(curr, thr)
                    || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
                {
                    return UserExit::Pending;
                }
                if give_turn {
                    // A creator may still own a userspace lock needed by
                    // exiting workers. Let it run until the very next trap,
                    // without entering a multi-syscall fast loop.
                    let reason = {
                        #[cfg(feature = "profile")]
                        let _user_prof = crate::profile::UserGuard::enter();
                        // SAFETY: IRQs are guarded above. User interrupts
                        // still return normally through the outer handler.
                        unsafe { uctx.run_irq_off() }
                    };
                    if matches!(reason, ReturnReason::Syscall) {
                        drop(irq.take());
                        axtask::yield_now();
                    }
                    return UserExit::Trap(reason);
                }
                continue;
            }
            if nr == Sysno::unlinkat as usize {
                if let Err(exit) = run_unlink_calls(curr, thr, uctx, guard) {
                    return exit;
                }
                let accounting = crate::profile::SyscallGuard::enter(nr);
                if let Some(res) = try_unlinkat_irq_off(uctx, guard) {
                    crate::profile::record_syscall_entry(true);
                    crate::syscall::set_result(uctx, res);
                    continue;
                }
                return UserExit::Retry(accounting);
            }
            if nr == Sysno::close as usize {
                let accounting = crate::profile::SyscallGuard::enter(nr);
                let mut release = None;
                // SAFETY: fresh UP syscall with no pending table borrow.
                if let Some(res) = unsafe {
                    crate::file::try_close_irq_off(thr, uctx.arg0() as i32, guard, Some(&mut release))
                } {
                    if let Some(file) = release {
                        // Closing is committed. Never look up this fd again:
                        // another task may reuse it as soon as we can sleep.
                        drop(irq.take());
                        axtask::future::poll_rt_preempt();
                        crate::profile::record_syscall_entry(true);
                        drop(file);
                        crate::syscall::set_result(uctx, res);
                        // Use the ordinary signal, preemption and timer return.
                        return UserExit::Pending;
                    }
                    crate::profile::record_syscall_entry(true);
                    crate::syscall::set_result(uctx, res);
                    #[cfg(not(feature = "profile"))]
                    {
                        *fast_trap = true;
                    }
                    continue;
                }
                return UserExit::Retry(accounting);
            }
            if nr == Sysno::rt_sigaction as usize {
                let accounting = crate::profile::SyscallGuard::enter(nr);
                #[cfg(not(feature = "profile"))]
                let sig_arg0 = uctx.arg0() as i32;
                if let Some(res) = crate::syscall::try_rt_sigaction_irq_off(uctx, thr, guard)
                {
                    crate::profile::record_syscall_entry(true);
                    crate::syscall::set_result(uctx, res);
                    #[cfg(not(feature = "profile"))]
                    {
                        *fast_trap = true;
                        fast_fd = sig_arg0;
                    }
                    continue;
                }
                return UserExit::Retry(accounting);
            }
            if nr == Sysno::fstat as usize
                || nr == Sysno::statx as usize
                || nr == linux_raw_sys::general::__NR_newfstatat as usize
            {
                let accounting = crate::profile::SyscallGuard::enter(nr);
                #[cfg(not(feature = "profile"))]
                let fstat_arg0 = uctx.arg0() as i32;
                if let Some(res) = crate::syscall::try_fstat_irq_off(uctx, guard) {
                    crate::profile::record_syscall_entry(true);
                    crate::syscall::set_result(uctx, res);
                    #[cfg(not(feature = "profile"))]
                    {
                        *fast_trap = true;
                        fast_fd = fstat_arg0;
                    }
                    continue;
                }
                return UserExit::Retry(accounting);
            }
            if nr == Sysno::openat as usize {
                // Only a resident, allocation-free create may complete here.
                // Release the IRQ guard before normal lookup or allocation.
                #[cfg(not(feature = "profile"))]
                if let Some(exit) = run_create_calls(curr, thr, uctx, guard) {
                    return exit;
                }
                let accounting = crate::profile::SyscallGuard::enter(nr);
                crate::profile::record_syscall_entry(true);
                if let Some(fd) = crate::syscall::try_create_irq_off(uctx, thr, guard) {
                    crate::syscall::set_result(uctx, Ok(fd));
                    #[cfg(not(feature = "profile"))]
                    {
                        *fast_trap = true;
                    }
                    continue;
                }
                drop(irq.take());
                axtask::future::poll_rt_preempt();
                let result = crate::syscall::sys_openat(
                    uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _, uctx.arg3() as _,
                );
                crate::syscall::set_result(uctx, result);
                #[cfg(feature = "profile")]
                drop(accounting);
                #[cfg(not(feature = "profile"))]
                let _ = accounting;
                irq.get_or_insert_with(NoPreemptIrqSave::new);
                // An open may have slept. Re-check task and timer state
                // before reusing the IRQ guard to enter userspace.
                if return_pending(curr, thr)
                    || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
                {
                    return UserExit::Pending;
                }
                continue;
            }
            // Give bounded file I/O a synchronous cache probe. On a miss the
            // outer dispatcher can still park a pipe or socket reader.
            if (nr == Sysno::write as usize && !(65..=16 * 1024).contains(&uctx.arg2()))
                || (nr == Sysno::read as usize && !(65..=memory_addr::PAGE_SIZE_4K).contains(&uctx.arg2()))
            {
                return UserExit::Trap(reason);
            }
            let accounting = crate::profile::SyscallGuard::enter(nr);
            #[cfg(not(feature = "profile"))]
            let result = if nr == Sysno::pselect6 as usize {
                let cache = select_cache
                    .get_or_insert_with(|| alloc::boxed::Box::new(crate::syscall::SelectCache::new()));
                crate::syscall::try_pselect6_cached_irq_off(uctx, thr, guard, cache)
            } else {
                crate::syscall::try_complete_irq_off(uctx, thr, guard)
            };
            #[cfg(feature = "profile")]
            let result = crate::syscall::try_complete_irq_off(uctx, thr, guard);
            let Some(result) = result else {
                return UserExit::Retry(accounting);
            };
            crate::profile::record_syscall_entry(true);
            crate::syscall::set_result(uctx, result);
            #[cfg(not(feature = "profile"))]
            if nr == Sysno::pselect6 as usize {
                *fast_trap = true;
            }
        }
    }
    let _user_prof = crate::profile::UserGuard::enter();
    UserExit::Trap(uctx.run())
}

#[inline]
fn return_to_user(curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext) {
    // Restoring a signal frame may have unblocked more pending signals.
    while check_signals(thr, uctx, None) {}

    // Any trap (syscall, page fault, IRQ, etc.) may have triggered a wakeup
    // or tick that set `need_resched` while returning through kernel mode.
    // Check `need_resched` before re-entering user space without extra
    // preempt-counter RMWs when no reschedule is pending.
    axtask::future::poll_due_timers();
    axtask::check_preempt_pending();

    set_timer_state(curr, thr, TimerState::User);
    curr.clear_interrupt();
}

#[inline(never)]
fn handle_user_exception(thr: &super::Thread, _uctx: &mut UserContext, reason: ReturnReason) {
    match reason {
        ReturnReason::PageFault(addr, flags) => {
            if !thr.proc_data.memory().aspace.lock().handle_page_fault(addr, flags) {
                info!(
                    "{:?}: segmentation fault at {:#x} {:?}",
                    thr.proc_data.proc, addr, flags
                );
                raise_signal_fatal(thr, SignalInfo::new_kernel(Signo::SIGSEGV));
            }
        }
        ReturnReason::Interrupt | ReturnReason::Syscall => unreachable!(),
        #[allow(unused_labels)]
        ReturnReason::Exception(exc_info) => 'exc: {
            // TODO: detailed handling
            let signo = match exc_info.kind() {
                ExceptionKind::Misaligned => {
                    #[cfg(target_arch = "loongarch64")]
                    if unsafe { _uctx.emulate_unaligned() }.is_ok() {
                        break 'exc;
                    }
                    Signo::SIGBUS
                }
                ExceptionKind::Breakpoint => Signo::SIGTRAP,
                ExceptionKind::IllegalInstruction => Signo::SIGILL,
                _ => Signo::SIGTRAP,
            };
            raise_signal_fatal(thr, SignalInfo::new_kernel(signo));
        }
        r => {
            warn!("Unexpected return reason: {r:?}");
            raise_signal_fatal(thr, SignalInfo::new_kernel(Signo::SIGSEGV));
        }
    }
}
