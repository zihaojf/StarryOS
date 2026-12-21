use alloc::sync::Arc;

use axhal::uspace::{ExceptionKind, ReturnReason, UserContext};
use axtask::TaskInner;
use starry_process::Pid;
use starry_signal::{SignalInfo, Signo};
use starry_vm::{VmMutPtr, VmPtr};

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
    mut uctx: UserContext,
    set_child_tid: usize,
) -> TaskInner {
    TaskInner::new_shared(
        move || {
            let curr = axtask::current();

            if let Some(tid) = (set_child_tid as *mut Pid).nullable() {
                tid.vm_write(curr.id().as_u64() as Pid).ok();
            }

            info!("Enter user space: ip={:#x}, sp={:#x}", uctx.ip(), uctx.sp());

            axtask::run_user_loop(|completed| {
                let curr = axtask::current();
                let thr = curr.as_thread();
                let mut irq = None;
                if let Some((read, saved)) = completed {
                    irq = saved;
                    PendingRead::complete(read, thr, &mut uctx, &mut irq);
                    finish_turn(&curr, thr, &mut uctx, &mut irq);
                }
                while !thr.pending_exit() {
                    let (reason, measured) = match run_user(&curr, thr, &mut uctx, &mut irq) {
                        UserExit::Trap(reason) => (reason, None),
                        UserExit::Retry(accounting) => (ReturnReason::Syscall, Some(accounting)),
                        UserExit::Park(read) => {
                            return Some(axtask::UserWait::new_irq_off(read, irq.take().unwrap()));
                        }
                        UserExit::Pending => {
                            // The result was already committed before a peer woke.
                            drop(irq.take());
                            return_to_user(&curr, thr, &mut uctx);
                            continue;
                        }
                    };
                    set_timer_state(&curr, thr, TimerState::Kernel);
                    match reason {
                        ReturnReason::Syscall => {
                            let accounting = measured.unwrap_or_else(|| crate::profile::SyscallGuard::enter(uctx.sysno()));
                            if let Some(guard) = irq.as_ref()
                                && is_fast_irq_off_sysno(uctx.sysno())
                                && !return_pending(&curr, thr)
                                && let Some(action) = crate::syscall::try_irq_off(&mut uctx, thr, guard)
                            {
                                crate::profile::record_syscall_entry(true);
                                match action {
                                    FastCall::Wait(endpoint) => {
                                        let read = PendingRead::new(endpoint, accounting);
                                        return Some(axtask::UserWait::new_irq_off(read, irq.take().unwrap()));
                                    }
                                    FastCall::Done(result) => {
                                        crate::syscall::set_result(&mut uctx, result);
                                        #[cfg(feature = "profile")]
                                        drop(accounting);
                                        finish_turn_fast(&curr, thr, &mut uctx, &mut irq);
                                        continue;
                                    }
                                    FastCall::DeliverSignal(result) => {
                                        crate::syscall::set_result(&mut uctx, result);
                                        #[cfg(feature = "profile")]
                                        drop(accounting);
                                        drop(irq.take());
                                        return_to_user(&curr, thr, &mut uctx);
                                        continue;
                                    }
                                }
                            }
                            // Fall back before blocking, resolving faults or
                            // running arbitrary file operations. Count only once.
                            drop(irq.take());
                            axtask::future::poll_rt_preempt();
                            if let Some(wait) = handle_syscall(&mut uctx, accounting) {
                                return Some(wait);
                            }
                        }
                        ReturnReason::PageFault(addr, flags) => {
                            let _pf_prof = crate::profile::PageFaultGuard::enter();
                            if let Some(guard) = irq.as_ref()
                                && !return_pending(&curr, thr)
                                && {
                                    let memory = thr.proc_data.memory.read();
                                    memory.aspace.try_lock().is_some_and(|mut space| {
                                        space.try_fault_irq_off(addr, flags, guard)
                                    })
                                }
                            {
                                #[cfg(feature = "profile")]
                                drop(_pf_prof);
                                finish_turn(&curr, thr, &mut uctx, &mut irq);
                                continue;
                            }
                            drop(irq.take());
                            handle_user_exception(thr, &mut uctx, reason);
                        }
                        ReturnReason::Interrupt => drop(irq.take()),
                        other => {
                            drop(irq.take());
                            handle_user_exception(thr, &mut uctx, other);
                        }
                    }
                    return_to_user(&curr, thr, &mut uctx);
                }
                None
            });
        },
        name,
        crate::config::KERNEL_STACK_SIZE,
    )
}

#[inline(always)]
fn is_fast_irq_off_sysno(nr: usize) -> bool {
    use syscalls::Sysno;
    const fn bit(s: Sysno) -> u64 { 1u64 << ((s as usize) & 63) }
    const W0: u64 = bit(Sysno::lseek) | bit(Sysno::read);
    const W1: u64 = bit(Sysno::write) | bit(Sysno::readv) | bit(Sysno::writev)
        | bit(Sysno::futex) | bit(Sysno::clock_gettime);
    const W2: u64 = bit(Sysno::kill) | bit(Sysno::tkill) | bit(Sysno::tgkill)
        | bit(Sysno::rt_sigprocmask)
        | bit(Sysno::getpid) | bit(Sysno::getppid) | bit(Sysno::gettid);
    const W3: u64 = bit(Sysno::sendto) | bit(Sysno::recvfrom);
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

#[inline]
fn finish_turn(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    irq: &mut Option<NoPreemptIrqSave>,
) {
    // A wake or a signal may have arrived during a blocked call. The
    // result has already been committed, so never replay that syscall.
    // The trap already charged the user interval before testing eligibility.
    // An armed timer alone does not forbid a bounded operation. Charge the
    // kernel interval here too and recheck for a signal raised by that charge.
    if irq.is_some() && !return_pending(curr, thr) {
        if thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
            set_timer_state(curr, thr, TimerState::User);
            if return_pending(curr, thr) {
                set_timer_state(curr, thr, TimerState::Kernel);
                drop(irq.take());
                return_to_user(curr, thr, uctx);
            }
        }
    } else {
        drop(irq.take());
        return_to_user(curr, thr, uctx);
    }
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(always)]
fn try_user_query_irq_off(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    guard: &NoPreemptIrqSave,
) -> Result<bool, UserExit> {
    use syscalls::Sysno;
    let nr = uctx.sysno();
    // Stream devices require neither a file position nor a page-cache
    // lookup. Keep short nonblocking operations inside the user loop.
    if (nr == Sysno::read as usize || nr == Sysno::write as usize) && uctx.arg2() <= 64 {
        use crate::file::{DescriptorFile, File, local_descriptor};
        if return_pending(curr, thr) || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed) {
            return Ok(false);
        }
        // SAFETY: UP with interrupts disabled. Device identity and flags
        // are immutable. A missing destination page takes the normal path.
        let mut waiting = None;
        let mut reader = None;
        let result = unsafe {
            local_descriptor(uctx.arg0() as i32, |entry| {
                if let DescriptorFile::Pipe(pipe) = entry
                    && (1..=8).contains(&uctx.arg2())
                {
                    if nr == Sysno::write as usize {
                        reader = pipe.try_send_waiting_irq_off(uctx.arg1() as _, uctx.arg2(), guard);
                    } else {
                        waiting = pipe.try_park_empty_irq_off(uctx.arg2(), guard);
                    }
                    return None;
                }
                let DescriptorFile::Other(file) = entry else { return None };
                let file = file.downcast_ref::<File>()?;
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
            return if return_pending(curr, thr) { Err(UserExit::Pending) } else { Ok(true) };
        }
        let Some(Some(done)) = result else { return Ok(false) };
        crate::profile::record_syscall_entry(true);
        let _prof = crate::profile::SyscallGuard::enter(nr);
        crate::syscall::set_result(uctx, done.map(|n| n as isize));
        return Ok(true);
    }
    let val = if nr == Sysno::getppid as usize {
        thr.proc_data.proc.parent().map_or(0, |p| p.pid()) as isize
    } else if nr == Sysno::getpid as usize {
        thr.proc_data.proc.pid() as isize
    } else if nr == Sysno::gettid as usize {
        curr.id().as_u64() as isize
    } else {
        return Ok(false);
    };
    if return_pending(curr, thr)
        || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
    {
        return Ok(false);
    }
    crate::profile::record_syscall_entry(true);
    let _prof = crate::profile::SyscallGuard::enter(nr);
    uctx.set_retval(val as usize);
    Ok(true)
}

enum UserExit {
    Trap(ReturnReason),
    Retry(crate::profile::SyscallGuard),
    Pending,
    Park(PendingRead),
}

#[inline(always)]
fn run_user(
    curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext,
    irq: &mut Option<NoPreemptIrqSave>,
) -> UserExit {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if axtask::SINGLE_CPU {
        irq.get_or_insert_with(NoPreemptIrqSave::new);
        loop {
            let reason = {
                let _user_prof = crate::profile::UserGuard::enter();
                // SAFETY: the saved guard covers every entry. A user IRQ is
                // delivered normally and exits this loop before scheduling.
                unsafe { uctx.run_irq_off() }
            };
            if !matches!(reason, ReturnReason::Syscall) {
                return UserExit::Trap(reason);
            }
            let guard = irq.as_ref().unwrap();
            match try_user_query_irq_off(curr, thr, uctx, guard) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(exit) => return exit,
            }

            // Keep synchronous metadata, signal-table and fd-set operations
            // out of the suspendable I/O path. A timer or pending work takes
            // the usual entry/return accounting path with all arguments intact.
            use syscalls::Sysno;
            let nr = uctx.sysno();
            // Short device I/O has already been tried. Pipes and sockets
            // can park a reader, so dispatch them directly to try_irq_off.
            if nr == Sysno::read as usize || nr == Sysno::write as usize {
                return UserExit::Trap(reason);
            }
            // The completion dispatcher owns its syscall set. Guard once,
            // then carry the same accounting object to a fallback on a miss.
            if return_pending(curr, thr)
                || thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
            {
                return UserExit::Trap(reason);
            }
            if nr == Sysno::openat as usize {
                // No suspended read can be produced by openat. Leave IRQ
                // exclusion before the pathname walk or any allocation.
                let accounting = crate::profile::SyscallGuard::enter(nr);
                crate::profile::record_syscall_entry(true);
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
            let accounting = crate::profile::SyscallGuard::enter(nr);
            let Some(result) = crate::syscall::try_complete_irq_off(uctx, thr, guard) else {
                return UserExit::Retry(accounting);
            };
            crate::profile::record_syscall_entry(true);
            crate::syscall::set_result(uctx, result);
            if return_pending(curr, thr) {
                return UserExit::Pending;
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
