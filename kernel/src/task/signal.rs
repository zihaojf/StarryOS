use axerrno::{AxError, AxResult, LinuxError};
use axhal::uspace::UserContext;
use axtask::{TaskInner, current};
use starry_process::Pid;
use starry_signal::{SignalInfo, SignalOSAction, SignalSet};

use super::{AsThread, Thread, do_exit, get_process_data, get_process_group, get_task};

pub fn check_signals(
    thr: &Thread,
    uctx: &mut UserContext,
    restore_blocked: Option<SignalSet>,
) -> bool {
    let Some((sig, os_action)) = thr.signal.check_signals(uctx, restore_blocked) else {
        return false;
    };

    let signo = sig.signo();
    match os_action {
        SignalOSAction::Terminate => {
            do_exit(signo as i32, true);
        }
        SignalOSAction::CoreDump => {
            // TODO: implement core dump
            do_exit(128 + signo as i32, true);
        }
        SignalOSAction::Stop => {
            // TODO: implement stop
            do_exit(1, true);
        }
        SignalOSAction::Continue => {
            // No handler frame will restore a temporarily replaced syscall mask.
            if let Some(mask) = restore_blocked {
                thr.signal.set_blocked(mask);
            }
        }
        SignalOSAction::Handler => {
            // do nothing
        }
    }
    true
}

pub fn with_blocked_signals(
    uctx: &mut UserContext,
    blocked: Option<SignalSet>,
    wait: impl FnOnce() -> AxResult<isize>,
) -> AxResult<isize> {
    let Some(mask) = blocked else {
        return wait();
    };
    let curr = current();
    let thr = curr.as_thread();
    let previous = thr.signal.set_blocked(mask);
    // A signal queued while blocked may already be deliverable with this mask.
    // Save the caller's EINTR and original mask in the signal frame, exactly
    // as sigsuspend does. The live context then holds the handler's argument.
    uctx.set_retval(-LinuxError::EINTR.code() as usize);
    if check_signals(thr, uctx, Some(previous)) {
        return Ok(uctx.retval() as isize);
    }
    let result = wait();
    if matches!(result, Err(AxError::Interrupted)) && check_signals(thr, uctx, Some(previous)) {
        return Ok(uctx.retval() as isize);
    }
    thr.signal.set_blocked(previous);
    result
}

pub(super) fn send_signal_thread_inner(task: &TaskInner, thr: &Thread, sig: SignalInfo) {
    if thr.signal.send_signal(sig) {
        task.interrupt();
    }
}

/// Sends a signal to a thread.
pub fn send_signal_to_thread(tgid: Option<Pid>, tid: Pid, sig: Option<SignalInfo>) -> AxResult<()> {
    let task = get_task(tid)?;
    let thread = task.try_as_thread().ok_or(AxError::OperationNotPermitted)?;
    if tgid.is_some_and(|tgid| thread.proc_data.proc.pid() != tgid) {
        return Err(AxError::NoSuchProcess);
    }

    if let Some(sig) = sig {
        info!("Send signal {:?} to thread {}", sig.signo(), tid);
        send_signal_thread_inner(&task, thread, sig);
    }

    Ok(())
}

/// Sends a signal to a process.
pub fn send_signal_to_process(pid: Pid, sig: Option<SignalInfo>) -> AxResult<()> {
    let proc_data = get_process_data(pid)?;

    if let Some(sig) = sig {
        send_signal_process_inner(&proc_data, sig);
    }

    Ok(())
}

pub(super) fn send_signal_process_inner(proc_data: &super::ProcessData, sig: SignalInfo) {
    let pid = proc_data.proc.pid();
    let signo = sig.signo();
    info!("Send signal {signo:?} to process {pid}");
    if let Some(tid) = proc_data.signal.send_signal(sig)
        && let Ok(task) = get_task(tid)
    {
        task.interrupt();
    }
}

/// Sends a signal to a process group.
pub fn send_signal_to_process_group(pgid: Pid, sig: Option<SignalInfo>) -> AxResult<()> {
    let pg = get_process_group(pgid)?;

    if let Some(sig) = sig {
        info!("Send signal {:?} to process group {}", sig.signo(), pgid);
        for proc in pg.processes() {
            send_signal_to_process(proc.pid(), Some(sig.clone()))?;
        }
    }

    Ok(())
}

/// Queue a synchronous hardware exception on the thread that took the trap.
/// The return-to-user path checks its pending queue before resuming it.
pub fn raise_signal_fatal(thr: &Thread, sig: SignalInfo) {
    let signo = sig.signo();
    if !thr.signal.send_signal(sig) {
        // A blocked or ignored synchronous fault cannot resume the instruction.
        do_exit(128 + signo as i32, true);
    }
}
