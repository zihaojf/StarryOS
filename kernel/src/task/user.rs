use alloc::sync::Arc;

use axhal::uspace::{ExceptionKind, ReturnReason, UserContext};
use axtask::TaskInner;
use starry_process::Pid;
use starry_signal::{SignalInfo, Signo};
use starry_vm::{VmMutPtr, VmPtr};

use super::{
    AsThread, TimerState, check_signals, raise_signal_fatal, set_timer_state,
};
use crate::syscall::handle_syscall;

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

            axtask::run_user_loop(|pending: Option<crate::syscall::PendingRead>| {
                let curr = axtask::current();
                let thr = curr.as_thread();
                if let Some(read) = pending {
                    read.complete(thr, &mut uctx);
                    return_to_user(&curr, thr, &mut uctx);
                }
                while !thr.pending_exit() {
                    let reason = run_user(&curr, thr, &mut uctx);

                    set_timer_state(&curr, thr, TimerState::Kernel);

                    match reason {
                        ReturnReason::Syscall => {
                            if let Some(wait) = handle_syscall(&mut uctx) {
                                return Some(wait);
                            }
                        }
                        ReturnReason::Interrupt => {}
                        other => handle_user_exception(thr, &mut uctx, other),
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
fn run_user(curr: &axtask::CurrentTask, thr: &super::Thread, uctx: &mut UserContext) -> ReturnReason {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if axtask::SINGLE_CPU {
        let _irq = kernel_guard::IrqSave::new();
        loop {
            let reason = {
                let _user_prof = crate::profile::UserGuard::enter();
                // SAFETY: _irq covers every entry. A non-query trap leaves
                // this scope before fault resolution or blocking work.
                unsafe { uctx.run_irq_off() }
            };
            if !matches!(reason, ReturnReason::Syscall)
                || !crate::syscall::try_user_query(uctx, curr, thr)
            {
                return reason;
            }
        }
    }
    let _user_prof = crate::profile::UserGuard::enter();
    uctx.run()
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
            let _pf_prof = crate::profile::PageFaultGuard::enter();
            if !thr.proc_data.aspace.lock().handle_page_fault(addr, flags) {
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
