use alloc::sync::Arc;

use axerrno::{AxError, AxResult};
use axfs::FS_CONTEXT;
use axhal::uspace::UserContext;
use axtask::{AxTaskExt, PreparedTask, current, spawn_registered_task};
use bitflags::bitflags;
use kspin::SpinNoIrq;
use linux_raw_sys::general::*;
use starry_process::Pid;
use starry_signal::Signo;
use starry_vm::VmMutPtr;

use crate::{
    file::{FileLike, PidFd, close_file_like},
    mm::copy_from_kernel,
    task::{
        AsThread, ProcessData, ProcessMemory, Thread, VforkDone, add_task_to_table, add_thread_to_table,
        new_clone_task,
    },
};

bitflags! {
    /// Options for use with [`sys_clone`] and [`sys_clone3`].
    #[derive(Debug, Clone, Copy, Default)]
    pub struct CloneFlags: u64 {
        /// The calling process and the child process run in the same memory space.
        const VM = CLONE_VM as u64;
        /// The caller and the child process share the same filesystem information.
        const FS = CLONE_FS as u64;
        /// The calling process and the child process share the same file descriptor table.
        const FILES = CLONE_FILES as u64;
        /// The calling process and the child process share the same table of signal handlers.
        const SIGHAND = CLONE_SIGHAND as u64;
        /// Sets pidfd to the child process's PID file descriptor.
        const PIDFD = CLONE_PIDFD as u64;
        /// If the calling process is being traced, then trace the child also.
        const PTRACE = CLONE_PTRACE as u64;
        /// The execution of the calling process is suspended until the child releases
        /// its virtual memory resources via a call to execve(2) or _exit(2) (as with vfork(2)).
        const VFORK = CLONE_VFORK as u64;
        /// The parent of the new child (as returned by getppid(2)) will be the same
        /// as that of the calling process.
        const PARENT = CLONE_PARENT as u64;
        /// The child is placed in the same thread group as the calling process.
        const THREAD = CLONE_THREAD as u64;
        /// The cloned child is started in a new mount namespace.
        const NEWNS = CLONE_NEWNS as u64;
        /// The child and the calling process share a single list of System V
        /// semaphore adjustment values.
        const SYSVSEM = CLONE_SYSVSEM as u64;
        /// The TLS (Thread Local Storage) descriptor is set to tls.
        const SETTLS = CLONE_SETTLS as u64;
        /// Store the child thread ID in the parent's memory.
        const PARENT_SETTID = CLONE_PARENT_SETTID as u64;
        /// Clear (zero) the child thread ID in child memory when the child exits,
        /// and do a wakeup on the futex at that address.
        const CHILD_CLEARTID = CLONE_CHILD_CLEARTID as u64;
        /// A tracing process cannot force `CLONE_PTRACE` on this child process.
        const UNTRACED = CLONE_UNTRACED as u64;
        /// Store the child thread ID in the child's memory.
        const CHILD_SETTID = CLONE_CHILD_SETTID as u64;
        /// Create the process in a new cgroup namespace.
        const NEWCGROUP = CLONE_NEWCGROUP as u64;
        /// Create the process in a new UTS namespace.
        const NEWUTS = CLONE_NEWUTS as u64;
        /// Create the process in a new IPC namespace.
        const NEWIPC = CLONE_NEWIPC as u64;
        /// Create the process in a new user namespace.
        const NEWUSER = CLONE_NEWUSER as u64;
        /// Create the process in a new PID namespace.
        const NEWPID = CLONE_NEWPID as u64;
        /// Create the process in a new network namespace.
        const NEWNET = CLONE_NEWNET as u64;
        /// The new process shares an I/O context with the calling process.
        const IO = CLONE_IO as u64;
        /// Clear signal handlers on clone (since Linux 5.5).
        const CLEAR_SIGHAND = 0x100000000u64;
        /// Clone into specific cgroup (since Linux 5.7).
        const INTO_CGROUP = 0x200000000u64;
        /// (Deprecated) Causes the parent not to receive a signal when the child terminated.
        const DETACHED = CLONE_DETACHED as u64;
    }
}

/// Keep a voluntary scheduling decision local to this syscall. No pending
/// state can survive a signal, an exec or reuse of the creator's task.
pub struct CloneOutcome {
    pub(crate) tid: isize,
    pub(crate) give_turn: bool,
    /// A lone new worker can run before its creator starts an untimed wait.
    pub(crate) lone_worker: bool,
}

impl CloneOutcome {
    // The generic dispatcher does not control the next user entry.
    pub(crate) fn complete(self) -> isize {
        if self.give_turn {
            axtask::yield_now();
        }
        self.tid
    }
}

/// Unified arguments for clone/clone3/fork/vfork.
#[derive(Debug, Clone, Copy, Default)]
pub struct CloneArgs {
    pub flags: CloneFlags,
    pub exit_signal: u64,
    pub stack: usize,
    pub tls: usize,
    pub parent_tid: usize,
    pub child_tid: usize,
    pub pidfd: usize,
}

impl CloneArgs {
    fn validate(&self) -> AxResult<()> {
        let Self {
            flags, exit_signal, ..
        } = self;

        if *exit_signal > 0 && flags.intersects(CloneFlags::THREAD | CloneFlags::PARENT) {
            return Err(AxError::InvalidInput);
        }
        if flags.contains(CloneFlags::THREAD)
            && !flags.contains(CloneFlags::VM | CloneFlags::SIGHAND)
        {
            return Err(AxError::InvalidInput);
        }
        if flags.contains(CloneFlags::SIGHAND) && !flags.contains(CloneFlags::VM) {
            return Err(AxError::InvalidInput);
        }
        if flags.contains(CloneFlags::VFORK | CloneFlags::THREAD) {
            return Err(AxError::InvalidInput);
        }
        if flags.contains(CloneFlags::PIDFD | CloneFlags::DETACHED) {
            return Err(AxError::InvalidInput);
        }

        let namespace_flags = CloneFlags::NEWNS
            | CloneFlags::NEWIPC
            | CloneFlags::NEWNET
            | CloneFlags::NEWPID
            | CloneFlags::NEWUSER
            | CloneFlags::NEWUTS
            | CloneFlags::NEWCGROUP;

        if flags.intersects(namespace_flags) {
            warn!("sys_clone/sys_clone3: namespace flags detected, stub support only");
        }

        Ok(())
    }

    pub fn do_clone(self, uctx: &UserContext) -> AxResult<CloneOutcome> {
        self.validate()?;

        let Self {
            flags,
            exit_signal,
            stack,
            tls,
            parent_tid,
            child_tid,
            pidfd,
        } = self;

        debug!(
            "do_clone <= flags: {:?}, exit_signal: {}, stack: {:#x}, tls: {:#x}",
            flags, exit_signal, stack, tls
        );

        let exit_signal = if exit_signal > 0 {
            Some(Signo::from_repr(exit_signal as u8).ok_or(AxError::InvalidInput)?)
        } else {
            None
        };

        let set_child_tid = if flags.contains(CloneFlags::CHILD_SETTID) {
            child_tid
        } else {
            0
        };

        let curr = current();
        let parent_thread = curr.as_thread();
        let old_proc_data = &parent_thread.proc_data;
        let child_tls = flags.contains(CloneFlags::SETTLS).then_some(tls);

        // Fast path on UP: reuse a parked CLONE_THREAD worker from the same
        // process & file table without destroying/recreating TaskInner, kstack,
        // Thread, SignalSlot, or Arc handles.
        if axtask::SINGLE_CPU
            && flags.contains(CloneFlags::THREAD | CloneFlags::VM | CloneFlags::FS | CloneFlags::FILES | CloneFlags::SIGHAND)
            && !flags.contains(CloneFlags::PIDFD)
            && !flags.contains(CloneFlags::VFORK)
        {
            if let Some(task) = crate::task::take_pooled_worker(parent_thread) {
                let tid = task.renew_id().as_u64() as Pid;
                task.set_sched_param(curr.sched_policy(), curr.rt_priority());
                task.set_sched_reset_on_fork(curr.sched_reset_on_fork());
                if flags.contains(CloneFlags::PARENT_SETTID) && parent_tid != 0 {
                    crate::task::store_clone_tid(parent_tid as *mut Pid, tid);
                }
                let thr = task.as_thread();
                thr.prepare_start(uctx, set_child_tid, stack, child_tls);

                // Reset per-thread state in place.
                thr.clear_exit_for_reuse();
                thr.set_clear_child_tid(if flags.contains(CloneFlags::CHILD_CLEARTID) {
                    child_tid
                } else {
                    0
                });
                thr.set_robust_list_head(0);
                thr.timer_state.store(crate::task::TimerState::Kernel as u8, core::sync::atomic::Ordering::Relaxed);
                thr.timers_armed.store(false, core::sync::atomic::Ordering::Relaxed);
                thr.real_timer_armed.store(false, core::sync::atomic::Ordering::Relaxed);
                thr.time.borrow_mut().reset_fast();
                // Keep credentials in sync without cloning Arc<[u32]> when unchanged.
                {
                    let src = parent_thread.credentials.read();
                    let mut dst = thr.credentials.write();
                    dst.uid = src.uid;
                    dst.gid = src.gid;
                    if !alloc::sync::Arc::ptr_eq(&dst.groups, &src.groups) {
                        dst.groups = src.groups.clone();
                    }
                }
                thr.signal.reset_for_reuse(tid);
                let workers = old_proc_data.proc.add_thread_counted(tid);
                {
                    // A signal may find the replacement as soon as its TID
                    // is visible. Keep it off CPU until its start state and
                    // the creator's single wake have both been published.
                    // The reused-worker path is UP only. All faultable user
                    // accesses and credential setup are already complete.
                    let _guard = kernel_guard::NoPreempt::new();
                    add_thread_to_table(&task);
                    thr.park_state.store(1, core::sync::atomic::Ordering::Release);
                    axtask::unblock_owned_task(task);
                }
                let give_turn = axtask::SINGLE_CPU
                    && workers.is_multiple_of(32) && workers != 0
                    && curr.sched_policy() == axtask::SCHED_OTHER;
                return Ok(CloneOutcome {
                    tid: tid as _,
                    give_turn,
                    lone_worker: workers == 1,
                });
            }
        }

        let mut prepared = PreparedTask::from(new_clone_task(curr.clone_name()));
        let new_task = prepared.task_mut();
        #[cfg(target_arch = "riscv64")]
        {
            let _irq = kernel_guard::IrqSave::new();
            unsafe { new_task.ctx_mut().fp_state.inherit_current() };
        }
        if curr.sched_reset_on_fork() && !flags.contains(CloneFlags::THREAD) {
            new_task.set_sched_param(axtask::SCHED_OTHER, 0);
            new_task.set_sched_reset_on_fork(false);
        } else {
            new_task.set_sched_param(curr.sched_policy(), curr.rt_priority());
            new_task.set_sched_reset_on_fork(curr.sched_reset_on_fork());
        }

        let tid = new_task.id().as_u64() as Pid;
        if flags.contains(CloneFlags::PARENT_SETTID) && parent_tid != 0 {
            crate::task::store_clone_tid(parent_tid as *mut Pid, tid);
        }

        let new_proc_data = if flags.contains(CloneFlags::THREAD) {
            new_task
                .ctx_mut()
                .set_page_table_root(axhal::asm::read_user_page_table());
            old_proc_data.clone()
        } else {
            let proc = if flags.contains(CloneFlags::PARENT) {
                old_proc_data.proc.parent().ok_or(AxError::InvalidInput)?.fork(tid)
            } else {
                // Process::fork takes its own owning reference to the parent.
                old_proc_data.proc.fork(tid)
            };

            let (memory, root) = if flags.contains(CloneFlags::VM) {
                let memory = old_proc_data.memory();
                let root = memory.aspace.lock().page_table_root();
                (memory, root)
            } else {
                let parent = old_proc_data.memory();
                let aspace = parent.aspace.lock().try_clone()?;
                // Read the newly created root under the existing child lock.
                let root = {
                    let mut child = aspace.lock();
                    copy_from_kernel(&mut child)?;
                    child.page_table_root()
                };
                (ProcessMemory::new(aspace, parent.get_heap_top()), root)
            };
            new_task.ctx_mut().set_page_table_root(root);

            let signal_actions = if flags.contains(CloneFlags::SIGHAND) {
                old_proc_data.signal.actions()
            } else if flags.contains(CloneFlags::CLEAR_SIGHAND) {
                Arc::new(SpinNoIrq::new(Default::default()))
            } else {
                Arc::new(SpinNoIrq::new(old_proc_data.signal.actions().lock().clone()))
            };

            let mut proc_data = ProcessData::new(
                proc,
                old_proc_data.image.read().clone(),
                memory,
                signal_actions,
                exit_signal,
            );
            proc_data.set_umask(old_proc_data.umask());

            {
                let scope = &mut Arc::get_mut(&mut proc_data).unwrap().scope;
                let mut child_fs = FS_CONTEXT.scope_mut(scope);
                if flags.contains(CloneFlags::FS) {
                    child_fs.clone_from(&FS_CONTEXT);
                } else {
                    FS_CONTEXT.fork_into(&mut *child_fs);
                }
            }

            proc_data
        };

        let workers = new_proc_data.proc.add_thread_counted(tid);

        let parent_files = parent_thread.file_table.read();
        let files = if flags.contains(CloneFlags::FILES) {
            parent_files.clone()
        } else {
            Arc::new(crate::task::NoPreemptRwLock::new(parent_files.read().clone()))
        };
        drop(parent_files);
        let vfork = flags.contains(CloneFlags::VFORK).then(Arc::<VforkDone>::default);
        let thr = Thread::allocate(
            tid,
            new_proc_data,
            files,
            parent_thread.credentials.read().clone(),
            vfork.clone(),
        );
        thr.prepare_start(uctx, set_child_tid, stack, child_tls);
        if flags.contains(CloneFlags::CHILD_CLEARTID) {
            thr.set_clear_child_tid(child_tid);
        }
        if flags.contains(CloneFlags::PIDFD) && pidfd != 0 {
            let pidfd_obj = if flags.contains(CloneFlags::THREAD) {
                PidFd::new_thread(&thr, tid)
            } else {
                PidFd::new_process(&thr.proc_data)
            };
            let fd = pidfd_obj.add_to_fd_table(true)?;
            if let Err(err) = (pidfd as *mut i32).vm_write(fd) {
                let _ = close_file_like(fd);
                return Err(err.into());
            }
        }
        *new_task.task_ext_mut() = Some(AxTaskExt::from_impl(thr));

        spawn_registered_task(prepared, |task| {
            if flags.contains(CloneFlags::THREAD) {
                add_thread_to_table(task);
            } else {
                add_task_to_table(task);
            }
        });

        // Publish first, then sleep with no task, address-space or fd locks.
        let give_turn = if let Some(done) = vfork {
            done.wait();
            false
        } else {
            // One turn per pool's worth of live workers during UP fan-out.
            axtask::SINGLE_CPU && flags.contains(CloneFlags::THREAD)
                && workers.is_multiple_of(32) && workers != 0
                && curr.sched_policy() == axtask::SCHED_OTHER
        };
        Ok(CloneOutcome {
            tid: tid as _,
            give_turn,
            lone_worker: flags.contains(CloneFlags::THREAD) && workers == 1,
        })
    }
}

pub fn sys_clone(
    uctx: &UserContext,
    flags: u32,
    stack: usize,
    parent_tid: usize,
    #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))] child_tid: usize,
    tls: usize,
    #[cfg(not(any(target_arch = "x86_64", target_arch = "loongarch64")))] child_tid: usize,
) -> AxResult<CloneOutcome> {
    const FLAG_MASK: u32 = 0xff;
    let clone_flags = CloneFlags::from_bits_truncate((flags & !FLAG_MASK) as u64);
    let exit_signal = (flags & FLAG_MASK) as u64;

    if clone_flags.contains(CloneFlags::PIDFD | CloneFlags::PARENT_SETTID) {
        return Err(AxError::InvalidInput);
    }

    let args = CloneArgs {
        flags: clone_flags,
        exit_signal,
        stack,
        tls,
        parent_tid,
        child_tid,
        // In sys_clone, parent_tid is reused for pidfd when CLONE_PIDFD is set
        pidfd: if clone_flags.contains(CloneFlags::PIDFD) {
            parent_tid
        } else {
            0
        },
    };

    args.do_clone(uctx)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_fork(uctx: &UserContext) -> AxResult<isize> {
    sys_clone(uctx, SIGCHLD, 0, 0, 0, 0).map(CloneOutcome::complete)
}
