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
use starry_process::Pid;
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
    // Keep the snapshot alive across blocking and signal checks, but
    // avoid allocating a vector for an exact PID or the sole child.
    let single = match pid {
        WaitPid::Pid(id) => proc.child(id),
        WaitPid::Any => proc.only_child(),
        WaitPid::Pgid(_) => None,
    };
    let mut multiple;
    let children = if single.is_some() || matches!(pid, WaitPid::Pid(_)) {
        single.as_slice()
    } else {
        multiple = proc.children();
        if let WaitPid::Pgid(pgid) = pid {
            multiple.retain(|child| child.group().pgid() == pgid);
        }
        multiple.as_slice()
    };
    if children.is_empty() {
        return Err(AxError::from(LinuxError::ECHILD));
    }

    let check_children = || {
        if let Some(child) = children.iter().find(|child| child.is_zombie()) {
            if !options.contains(WaitOptions::WNOWAIT) {
                child.free();
            }
            if let Some(exit_code) = exit_code.nullable() {
                exit_code.vm_write(child.exit_code())?;
            }
            Ok(Some(child.pid() as _))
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
        proc_data.child_exit_event.register(cx.waker());
        match check_children().transpose() {
            Some(res) => Poll::Ready(res),
            None => Poll::Pending,
        }
    })))
    .map_err(AxError::from)?
}
