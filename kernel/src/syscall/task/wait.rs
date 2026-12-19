use alloc::vec::Vec;
use core::{future::poll_fn, task::Poll};

use axerrno::{AxError, AxResult, LinuxError};
use axtask::{
    current,
    future::{block_on, interruptible},
};
use bitflags::bitflags;
use linux_raw_sys::general::{
    __WALL, __WCLONE, __WNOTHREAD, WCONTINUED, WEXITED, WNOHANG, WNOWAIT, WUNTRACED,
};
use starry_process::{Pid, Process};
use starry_vm::{VmMutPtr, VmPtr};

use crate::task::AsThread;

bitflags! {
    #[derive(Debug)]
    struct WaitOptions: u32 {
        /// Do not block when there are no processes wishing to report status.
        const WNOHANG = WNOHANG;
        /// Report the status of selected processes which are stopped due to a
        /// `SIGTTIN`, `SIGTTOU`, `SIGTSTP`, or `SIGSTOP` signal.
        const WUNTRACED = WUNTRACED;
        /// Report the status of selected processes which have terminated.
        const WEXITED = WEXITED;
        /// Report the status of selected processes that have continued from a
        /// job control stop by receiving a `SIGCONT` signal.
        const WCONTINUED = WCONTINUED;
        /// Don't reap, just poll status.
        const WNOWAIT = WNOWAIT;

        /// Don't wait on children of other threads in this group
        const WNOTHREAD = __WNOTHREAD;
        /// Wait on all children, regardless of type
        const WALL = __WALL;
        /// Wait for "clone" children only.
        const WCLONE = __WCLONE;
    }
}

#[derive(Debug, Clone, Copy)]
enum WaitPid {
    /// Wait for any child process
    Any,
    /// Wait for the child whose process ID is equal to the value.
    Pid(Pid),
    /// Wait for any child process whose process group ID is equal to the value.
    Pgid(Pid),
}

impl WaitPid {
    fn apply(&self, child: &Process) -> bool {
        match self {
            WaitPid::Any => true,
            WaitPid::Pid(pid) => child.pid() == *pid,
            WaitPid::Pgid(pgid) => child.group().pgid() == *pgid,
        }
    }
}

pub fn sys_waitpid(pid: i32, exit_code: *mut i32, options: u32) -> AxResult<isize> {
    let options = WaitOptions::from_bits_truncate(options);
    info!("sys_waitpid <= pid: {pid:?}, options: {options:?}");

    let curr = current();
    let proc_data = &curr.as_thread().proc_data;
    let proc = &proc_data.proc;

    let pid = if pid == -1 {
        WaitPid::Any
    } else if pid == 0 {
        WaitPid::Pgid(proc.group().pgid())
    } else if pid > 0 {
        WaitPid::Pid(pid as _)
    } else {
        WaitPid::Pgid(-pid as _)
    };

    // FIXME: add back support for WALL & WCLONE, since ProcessData may drop before
    // Process now.
    // Keep references alive across polls, but never treat a stale reference
    // as proof that a sibling thread has not already reaped this child.
    let one;
    let group;
    let children = if let WaitPid::Pid(id) = pid {
        one = proc.child_by_pid(id).ok_or(AxError::from(LinuxError::ECHILD))?;
        core::slice::from_ref(&one)
    } else {
        group = proc
            .children()
            .into_iter()
            .filter(|child| pid.apply(child))
            .collect::<Vec<_>>();
        group.as_slice()
    };

    let check_children = || {
        let mut running = false;
        for child in children {
            if !child.is_zombie() {
                running = true;
                continue;
            }
            if !proc.claim_exited_child(child, !options.contains(WaitOptions::WNOWAIT)) {
                continue;
            }
            // No child-list lock is held while touching userspace.
            if let Some(exit_code) = exit_code.nullable() {
                exit_code.vm_write(child.exit_code())?;
            }
            return Ok(Some(child.pid() as _));
        }
        if !running {
            Err(AxError::from(LinuxError::ECHILD))
        } else if options.contains(WaitOptions::WNOHANG) {
            Ok(Some(0))
        } else {
            Ok(None)
        }
    };

    // Completed and nonblocking waits must succeed even with a pending signal.
    if let Some(result) = check_children()? {
        return Ok(result);
    }

    // Let userspace handle signals while a child is still running. In
    // particular, lmbench's alarm handler must be able to kill a stuck child.
    // Retrying EINTR here delays that handler until the child exits itself.
    block_on(interruptible(poll_fn(|cx| {
        // Register before checking to avoid losing an exit notification.
        proc_data.register_child_exit(cx.waker());
        match check_children().transpose() {
            Some(res) => Poll::Ready(res),
            None => Poll::Pending,
        }
    })))
    .map_err(AxError::from)?
}
