mod fast;
pub(crate) use fast::{
    FastCall, SelectCache, ShortIoResult, cached_file_burst_io, cached_file_io,
    complete_short_recv, direct_mem_burst_io, direct_mem_burst_io_args, direct_mem_file_io,
    pin_socket, short_socket_io, socket_io, try_clock_gettime_irq_off, try_complete_irq_off,
    is_untimed_futex_wait, try_futex_irq_off, try_irq_off, try_pselect6_cached_irq_off,
    try_signal_frame_irq_off, try_socket_nonblock_irq_off,
};
mod fs;
mod io_mpx;
mod ipc;
mod mm;
mod net;
mod resources;
mod signal;
mod sync;
mod sys;
mod task;
mod time;

use axerrno::{AxError, LinuxError};
use axhal::uspace::UserContext;
use syscalls::Sysno;

pub use self::{
    fs::*, io_mpx::*, ipc::*, mm::*, net::*, resources::*, signal::*, sync::*, sys::*, task::*,
    time::*,
};
use crate::task::AsThread;

pub(crate) enum ReadEndpoint {
    Pipe(alloc::sync::Arc<crate::file::Pipe>),
    Socket(alloc::sync::Arc<crate::file::Socket>),
    /// Every variant carries a single pin. The trap frame retains the request.
    SocketReq(alloc::sync::Arc<crate::file::Socket>),
}

/// The trap frame already owns the read arguments. It cannot be modified
/// by signal delivery until this operation has completed on the original mm.
pub(crate) struct PendingRead {
    endpoint: ReadEndpoint,
    _accounting: crate::profile::SyscallGuard,
}

impl PendingRead {
    #[inline]
    pub(crate) fn new(endpoint: ReadEndpoint, accounting: crate::profile::SyscallGuard) -> Self {
        Self { endpoint, _accounting: accounting }
    }

    #[inline]
    pub(crate) fn new_socket(
        socket: alloc::sync::Arc<crate::file::Socket>,
        accounting: crate::profile::SyscallGuard,
    ) -> Self {
        Self {
            endpoint: ReadEndpoint::SocketReq(socket),
            _accounting: accounting,
        }
    }

    // The waiting task has not returned to user mode or delivered a signal.
    // read has no flag argument; never interpret its unused registers.
    #[inline]
    fn parked_recv_flags(uctx: &UserContext) -> Option<axnet::RecvFlags> {
        use linux_raw_sys::net::{MSG_DONTWAIT, MSG_PEEK, MSG_TRUNC};
        let mut opts = axnet::RecvFlags::empty();
        if uctx.sysno() == Sysno::read as usize {
            return Some(opts);
        }
        if uctx.sysno() != Sysno::recvfrom as usize {
            return None;
        }
        let flags = uctx.arg3() as u32;
        if flags & !(MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT) != 0 {
            return None;
        }
        opts.set(axnet::RecvFlags::PEEK, flags & MSG_PEEK != 0);
        opts.set(axnet::RecvFlags::TRUNCATE, flags & MSG_TRUNC != 0);
        opts.set(axnet::RecvFlags::DONTWAIT, flags & MSG_DONTWAIT != 0);
        Some(opts)
    }

    #[inline(always)]
    pub(crate) fn is_pipe(&self) -> bool {
        matches!(self.endpoint, ReadEndpoint::Pipe(_))
    }

    /// Complete a short-message UDP yield without dropping the session's pin.
    /// Returns `true` if completed on the IRQ-off fast path and `socket` may be
    /// reused by the caller's session loop.
    #[inline]
    pub(crate) fn finish_short_yield(
        socket: &alloc::sync::Arc<crate::file::Socket>,
        flags: axnet::RecvFlags,
        uctx: &mut UserContext,
        irq: &mut Option<kernel_guard::NoPreemptIrqSave>,
    ) -> bool {
        if let Some(guard) = irq.as_ref()
            && alloc::sync::Arc::strong_count(socket) > 1
            && !axtask::current().user_return_pending()
            && let Some(n) = fast::complete_short_recv(socket, uctx, flags, guard)
        {
            uctx.set_retval(n);
            return true;
        }
        drop(irq.take());
        let buf = uctx.arg1() as *mut u8;
        let len = uctx.arg2();
        let from = uctx.sysno() == Sysno::recvfrom as usize;
        let result = net::recv_impl(
            socket,
            crate::mm::VmBytesMut::new(buf, len),
            if from { uctx.arg3() as _ } else { 0 },
            crate::mm::UserPtr::from(if from { uctx.arg4() } else { 0 }),
            crate::mm::UserPtr::from(if from { uctx.arg5() } else { 0 }),
            None,
        );
        set_result(uctx, result);
        false
    }

    // A wildcard UDP socket is never registered with a local-only
    // waiter. Keep this schedulable retry separate from the context-switch
    // path, where a socket always owns a real reader registration.
    #[inline(never)]
    pub(crate) fn yield_socket(
        socket: alloc::sync::Arc<crate::file::Socket>, _accounting: crate::profile::SyscallGuard,
        uctx: &mut UserContext, irq: &mut Option<kernel_guard::NoPreemptIrqSave>,
    ) {
        drop(irq.take());
        axtask::yield_now();
        *irq = Some(kernel_guard::NoPreemptIrqSave::new());
        Self::finish_socket(socket, uctx, irq);
    }

    #[inline]
    fn finish_socket(
        socket: alloc::sync::Arc<crate::file::Socket>, uctx: &mut UserContext,
        irq: &mut Option<kernel_guard::NoPreemptIrqSave>,
    ) {
        if let Some(guard) = irq.as_ref()
            && alloc::sync::Arc::strong_count(&socket) > 1
            && !axtask::current().user_return_pending()
            && let Some(FastCall::Done(result)) = fast::socket_io(&socket, uctx, guard, false)
        {
            set_result(uctx, result);
            return;
        }
        drop(irq.take());
        // A sibling may have closed and reused the original fd.
        // On a signal, cold user page or lost race, keep using the
        // socket pinned before sleeping.
        let buf = uctx.arg1() as *mut u8;
        let len = uctx.arg2();
        let from = uctx.sysno() == Sysno::recvfrom as usize;
        let result = net::recv_impl(
            &socket,
            crate::mm::VmBytesMut::new(buf, len),
            if from { uctx.arg3() as _ } else { 0 },
            crate::mm::UserPtr::from(if from { uctx.arg4() } else { 0 }),
            crate::mm::UserPtr::from(if from { uctx.arg5() } else { 0 }),
            None,
        );
        set_result(uctx, result);
    }

    #[inline]
    pub(crate) fn complete_pipe(
        self, thread: &crate::task::Thread, uctx: &mut UserContext,
        irq: &mut Option<kernel_guard::NoPreemptIrqSave>,
    ) {
        let buf = uctx.arg1() as *mut u8;
        let len = uctx.arg2();
        let ReadEndpoint::Pipe(endpoint) = self.endpoint else {
            return;
        };
        // A close by another thread can leave this pin as the final
        // reference. Release it with IRQs restored in that case.
        if let Some(guard) = irq.as_ref()
            && alloc::sync::Arc::strong_count(&endpoint) > 1
            && let Some((bytes, n)) = thread.take_pipe_bytes()
        {
            debug_assert!(n <= len);
            // This resumes the outer user loop directly, never a nested
            // copy. Commit a resident mailbox delivery before the next trap.
            if crate::mm::write_resident_token(buf, bytes, n, guard) {
                uctx.set_retval(n);
                return;
            }
            drop(irq.take());
            let result = starry_vm::vm_write_slice(buf, &bytes[..n])
                .map(|_| n as isize).map_err(AxError::from);
            finish_io(uctx, Sysno::read, result);
            return;
        }
        drop(irq.take());
        let result = endpoint.complete_short_read(thread, buf, len);
        finish_io(uctx, Sysno::read, result.map(|n| n as isize));
    }

    #[inline(never)]
    pub(crate) fn complete(
        self, thread: &crate::task::Thread, uctx: &mut UserContext,
        irq: &mut Option<kernel_guard::NoPreemptIrqSave>,
    ) -> Option<(alloc::sync::Arc<crate::file::Socket>, i32)> {
        match self.endpoint {
            ReadEndpoint::Pipe(_) => {
                self.complete_pipe(thread, uctx, irq);
                None
            }
            ReadEndpoint::Socket(socket) => {
                socket.0.finish_loopback_read();
                Self::finish_socket(socket, uctx, irq);
                None
            }
            ReadEndpoint::SocketReq(socket) => {
                socket.0.finish_loopback_read();
                if let Some(guard) = irq.as_ref()
                    && alloc::sync::Arc::strong_count(&socket) > 1
                    && !axtask::current().user_return_pending()
                    && let Some(flags) = Self::parked_recv_flags(uctx)
                    && let Some(n) = fast::complete_short_recv(&socket, uctx, flags, guard)
                {
                    // set_retval overwrites the fd argument on both ABIs.
                    let fd = uctx.arg0() as i32;
                    uctx.set_retval(n);
                    return Some((socket, fd));
                }
                Self::finish_socket(socket, uctx, irq);
                None
            }
        }
    }
}

// Keep ordinary I/O out of the large syscall dispatch frame. Both paths
// share accounting and the caller's signal/preemption checks.
#[inline]
pub(crate) fn handle_syscall(
    uctx: &mut UserContext, _syscall_prof: crate::profile::SyscallGuard,
) -> Option<axtask::UserWait<PendingRead>> {
    let nr = uctx.sysno();
    let sysno = if nr == Sysno::read as usize {
        Some(Sysno::read)
    } else if nr == Sysno::write as usize {
        Some(Sysno::write)
    } else if nr == Sysno::unlinkat as usize {
        Some(Sysno::unlinkat)
    } else if nr == Sysno::openat as usize {
        Some(Sysno::openat)
    } else if nr == Sysno::close as usize {
        Some(Sysno::close)
    } else if nr == Sysno::kill as usize {
        Some(Sysno::kill)
    } else if nr == Sysno::rt_sigreturn as usize {
        Some(Sysno::rt_sigreturn)
    } else if nr == Sysno::rt_sigaction as usize {
        Some(Sysno::rt_sigaction)
    } else if nr == Sysno::getppid as usize {
        Some(Sysno::getppid)
    } else if nr == Sysno::pselect6 as usize {
        Some(Sysno::pselect6)
    } else {
        Sysno::new(nr)
    };
    crate::profile::record_syscall_entry(sysno.is_some());
    let Some(sysno) = sysno else {
        warn!("Invalid syscall number: {}", uctx.sysno());
        uctx.set_retval(-LinuxError::ENOSYS.code() as _);
        return None;
    };

    trace!("Syscall {sysno:?}");

    let result = match sysno {
        Sysno::read => match sys_read(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _) {
            core::ops::ControlFlow::Continue(result) => result,
            core::ops::ControlFlow::Break(wait) => {
                return Some(wait.map(|endpoint| PendingRead::new(ReadEndpoint::Pipe(endpoint), _syscall_prof)));
            }
        },
        Sysno::write => sys_write(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::openat => sys_openat(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::close => sys_close(uctx.arg0() as _),
        // Do not keep the generic dispatch frame live across a sleep.
        // The normal signal, CPU accounting and reschedule checks still
        // run at the common return to userspace.
        Sysno::nanosleep => sys_nanosleep(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::clock_nanosleep => sys_clock_nanosleep(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::clock_gettime => sys_clock_gettime(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::unlinkat => sys_unlinkat(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        _ => {
            handle_other_syscall(uctx, sysno);
            return None;
        }
    };
    finish_io(uctx, sysno, result);
    None
}

#[inline]
fn finish_io(uctx: &mut UserContext, sysno: Sysno, result: axerrno::AxResult<isize>) {
    debug!("Syscall {sysno} return {result:?}");
    set_result(uctx, result);
}

#[inline(always)]
pub(crate) fn set_result(uctx: &mut UserContext, result: axerrno::AxResult<isize>) {
    uctx.set_retval(result.unwrap_or_else(|err| -LinuxError::from(err).code() as _) as _);
}

#[inline(never)]
fn handle_other_syscall(uctx: &mut UserContext, sysno: Sysno) {
    let result = match sysno {
        // fs ctl
        Sysno::ioctl => sys_ioctl(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::chdir => sys_chdir(uctx.arg0() as _),
        Sysno::fchdir => sys_fchdir(uctx.arg0() as _),
        Sysno::chroot => sys_chroot(uctx.arg0() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::mkdir => sys_mkdir(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::mkdirat => sys_mkdirat(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::getdents64 => sys_getdents64(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::link => sys_link(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::linkat => sys_linkat(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::rmdir => sys_rmdir(uctx.arg0() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::unlink => sys_unlink(uctx.arg0() as _),
        Sysno::getcwd => sys_getcwd(uctx.arg0() as _, uctx.arg1() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::symlink => sys_symlink(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::symlinkat => sys_symlinkat(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::rename => sys_rename(uctx.arg0() as _, uctx.arg1() as _),
        #[cfg(not(target_arch = "riscv64"))]
        Sysno::renameat => sys_renameat(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::renameat2 => sys_renameat2(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::sync => sys_sync(),
        Sysno::syncfs => sys_syncfs(uctx.arg0() as _),

        // file ops
        #[cfg(target_arch = "x86_64")]
        Sysno::chown => sys_chown(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::lchown => sys_lchown(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::fchown => sys_fchown(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::fchownat => sys_fchownat(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::chmod => sys_chmod(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::fchmod => sys_fchmod(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::fchmodat | Sysno::fchmodat2 => sys_fchmodat(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::readlink => sys_readlink(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::readlinkat => sys_readlinkat(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::utime => sys_utime(uctx.arg0() as _, uctx.arg1() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::utimes => sys_utimes(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::utimensat => sys_utimensat(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),

        // fd ops
        #[cfg(target_arch = "x86_64")]
        Sysno::open => sys_open(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::close_range => sys_close_range(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::dup => sys_dup(uctx.arg0() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::dup2 => sys_dup2(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::dup3 => sys_dup3(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::fcntl => sys_fcntl(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::flock => sys_flock(uctx.arg0() as _, uctx.arg1() as _),

        // io
        Sysno::readv => sys_readv(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::writev => sys_writev(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::lseek => sys_lseek(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::truncate => sys_truncate(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::ftruncate => sys_ftruncate(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::fallocate => sys_fallocate(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::fsync => sys_fsync(uctx.arg0() as _),
        Sysno::fdatasync => sys_fdatasync(uctx.arg0() as _),
        Sysno::fadvise64 => sys_fadvise64(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::pread64 => sys_pread64(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::pwrite64 => sys_pwrite64(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::preadv => sys_preadv(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::pwritev => sys_pwritev(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::preadv2 => sys_preadv2(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg5() as _,
        ),
        Sysno::pwritev2 => sys_pwritev2(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg5() as _,
        ),
        Sysno::sendfile => sys_sendfile(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::copy_file_range => sys_copy_file_range(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
            uctx.arg5() as _,
        ),
        Sysno::splice => sys_splice(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
            uctx.arg5() as _,
        ),

        // io mpx
        #[cfg(target_arch = "x86_64")]
        Sysno::poll => sys_poll(uctx.arg0().into(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::ppoll => sys_ppoll(
            uctx,
            uctx.arg0().into(),
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::select => sys_select(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3().into(),
            uctx.arg4().into(),
        ),
        Sysno::pselect6 => sys_pselect6(
            uctx,
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3().into(),
            uctx.arg4().into(),
            uctx.arg5().into(),
        ),
        Sysno::epoll_create1 => sys_epoll_create1(uctx.arg0() as _),
        Sysno::epoll_ctl => sys_epoll_ctl(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
        ),
        Sysno::epoll_pwait => sys_epoll_pwait(
            uctx,
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4().into(),
            uctx.arg5() as _,
        ),
        Sysno::epoll_pwait2 => sys_epoll_pwait2(
            uctx,
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4().into(),
            uctx.arg5() as _,
        ),

        // fs mount
        Sysno::mount => sys_mount(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ) as _,
        Sysno::umount2 => sys_umount2(uctx.arg0() as _, uctx.arg1() as _) as _,

        // pipe
        Sysno::pipe2 => sys_pipe2(uctx.arg0() as _, uctx.arg1() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::pipe => sys_pipe2(uctx.arg0() as _, 0),

        // event
        Sysno::eventfd2 => sys_eventfd2(uctx.arg0() as _, uctx.arg1() as _),

        // pidfd
        Sysno::pidfd_open => sys_pidfd_open(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::pidfd_getfd => sys_pidfd_getfd(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::pidfd_send_signal => sys_pidfd_send_signal(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),

        // memfd
        Sysno::memfd_create => sys_memfd_create(uctx.arg0().into(), uctx.arg1() as _),

        // fs stat
        #[cfg(target_arch = "x86_64")]
        Sysno::stat => sys_stat(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::fstat => sys_fstat(uctx.arg0() as _, uctx.arg1() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::lstat => sys_lstat(uctx.arg0() as _, uctx.arg1() as _),
        #[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
        Sysno::newfstatat => sys_fstatat(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        #[cfg(not(any(target_arch = "x86_64", target_arch = "riscv64")))]
        Sysno::fstatat => sys_fstatat(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::statx => sys_statx(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::access => sys_access(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::faccessat => sys_faccessat2(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _, 0),
        Sysno::faccessat2 => sys_faccessat2(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::statfs => sys_statfs(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::fstatfs => sys_fstatfs(uctx.arg0() as _, uctx.arg1() as _),

        // mm
        Sysno::brk => sys_brk(uctx.arg0() as _),
        Sysno::mmap => sys_mmap(
            uctx.arg0(),
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
            uctx.arg5() as _,
        ),
        Sysno::munmap => sys_munmap(uctx.arg0(), uctx.arg1() as _),
        Sysno::mprotect => sys_mprotect(uctx.arg0(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::mincore => sys_mincore(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::mremap => sys_mremap(
            uctx.arg0(),
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::madvise => sys_madvise(uctx.arg0(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::msync => sys_msync(uctx.arg0(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::mlock => sys_mlock(uctx.arg0(), uctx.arg1() as _),
        Sysno::mlock2 => sys_mlock2(uctx.arg0(), uctx.arg1() as _, uctx.arg2() as _),

        // task info
        Sysno::getpid => sys_getpid(),
        Sysno::getppid => sys_getppid(),
        Sysno::gettid => sys_gettid(),
        Sysno::getrusage => sys_getrusage(uctx.arg0() as _, uctx.arg1() as _),

        // task sched
        Sysno::sched_yield => sys_sched_yield(),
        Sysno::sched_getaffinity => {
            sys_sched_getaffinity(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _)
        }
        Sysno::sched_setaffinity => {
            sys_sched_setaffinity(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _)
        }
        Sysno::sched_getscheduler => sys_sched_getscheduler(uctx.arg0() as _),
        Sysno::sched_setscheduler => {
            sys_sched_setscheduler(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _)
        }
        Sysno::sched_getparam => sys_sched_getparam(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::getpriority => sys_getpriority(uctx.arg0() as _, uctx.arg1() as _),

        // task ops
        Sysno::execve => sys_execve(uctx, uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::set_tid_address => sys_set_tid_address(uctx.arg0()),
        #[cfg(target_arch = "x86_64")]
        Sysno::arch_prctl => sys_arch_prctl(uctx, uctx.arg0() as _, uctx.arg1() as _),
        Sysno::prctl => sys_prctl(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::prlimit64 => sys_prlimit64(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::capget => sys_capget(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::capset => sys_capset(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::umask => sys_umask(uctx.arg0() as _),
        Sysno::setreuid => sys_setreuid(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::setresuid => sys_setresuid(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::getresuid => sys_getresuid(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::getresgid => sys_getresgid(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::setregid => sys_setregid(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::setresgid => sys_setresgid(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::get_mempolicy => sys_get_mempolicy(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),

        // task management
        Sysno::clone => sys_clone(
            uctx,
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2(),
            uctx.arg3(),
            uctx.arg4(),
        ).map(CloneOutcome::complete),
        Sysno::clone3 => sys_clone3(
            uctx,
            uctx.arg0() as _, // args_ptr
            uctx.arg1() as _, // args_size
        ).map(CloneOutcome::complete),
        #[cfg(target_arch = "x86_64")]
        Sysno::fork => sys_fork(uctx),
        Sysno::exit => sys_exit(uctx.arg0() as _),
        Sysno::exit_group => sys_exit_group(uctx.arg0() as _),
        Sysno::wait4 => sys_waitpid(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::getsid => sys_getsid(uctx.arg0() as _),
        Sysno::setsid => sys_setsid(),
        Sysno::getpgid => sys_getpgid(uctx.arg0() as _),
        Sysno::setpgid => sys_setpgid(uctx.arg0() as _, uctx.arg1() as _),

        // signal
        Sysno::rt_sigprocmask => sys_rt_sigprocmask(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::rt_sigaction => sys_rt_sigaction(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::rt_sigpending => sys_rt_sigpending(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::rt_sigreturn => sys_rt_sigreturn(uctx),
        Sysno::rt_sigtimedwait => sys_rt_sigtimedwait(
            uctx,
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::rt_sigsuspend => sys_rt_sigsuspend(uctx, uctx.arg0() as _, uctx.arg1() as _),
        Sysno::kill => sys_kill(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::tkill => sys_tkill(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::tgkill => sys_tgkill(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::rt_sigqueueinfo => sys_rt_sigqueueinfo(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::rt_tgsigqueueinfo => sys_rt_tgsigqueueinfo(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::sigaltstack => sys_sigaltstack(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::futex => sys_futex(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
            uctx.arg5() as _,
        ),
        Sysno::get_robust_list => {
            sys_get_robust_list(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _)
        }
        Sysno::set_robust_list => sys_set_robust_list(uctx.arg0() as _, uctx.arg1() as _),

        // sys
        Sysno::getuid => sys_getuid(),
        Sysno::geteuid => sys_geteuid(),
        Sysno::getgid => sys_getgid(),
        Sysno::getegid => sys_getegid(),
        Sysno::setuid => sys_setuid(uctx.arg0() as _),
        Sysno::setgid => sys_setgid(uctx.arg0() as _),
        Sysno::getgroups => sys_getgroups(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::setgroups => sys_setgroups(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::uname => sys_uname(uctx.arg0() as _),
        Sysno::sysinfo => sys_sysinfo(uctx.arg0() as _),
        Sysno::syslog => sys_syslog(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::getrandom => sys_getrandom(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::seccomp => sys_seccomp(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::reboot => sys_reboot(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        #[cfg(target_arch = "riscv64")]
        Sysno::riscv_flush_icache => sys_riscv_flush_icache(),

        // sync
        Sysno::membarrier => sys_membarrier(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),

        // time
        Sysno::gettimeofday => sys_gettimeofday(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::times => sys_times(uctx.arg0() as _),
        Sysno::clock_getres => sys_clock_getres(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::getitimer => sys_getitimer(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::setitimer => sys_setitimer(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),

        // msg
        Sysno::msgget => sys_msgget(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::msgsnd => sys_msgsnd(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::msgrcv => sys_msgrcv(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::msgctl => sys_msgctl(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),

        // shm
        Sysno::shmget => sys_shmget(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::shmat => sys_shmat(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::shmctl => sys_shmctl(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2().into()),
        Sysno::shmdt => sys_shmdt(uctx.arg0() as _),

        // net
        Sysno::socket => sys_socket(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::socketpair => sys_socketpair(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
        ),
        Sysno::bind => sys_bind(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::connect => sys_connect(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::getsockname => {
            sys_getsockname(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2().into())
        }
        Sysno::getpeername => {
            sys_getpeername(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2().into())
        }
        Sysno::listen => sys_listen(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::accept => sys_accept(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2().into()),
        Sysno::accept4 => sys_accept4(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::shutdown => sys_shutdown(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::sendto => sys_sendto(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4().into(),
            uctx.arg5() as _,
        ),
        Sysno::recvfrom => sys_recvfrom(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4().into(),
            uctx.arg5().into(),
        ),
        Sysno::sendmsg => sys_sendmsg(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::recvmsg => sys_recvmsg(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::getsockopt => sys_getsockopt(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4().into(),
        ),
        Sysno::setsockopt => sys_setsockopt(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),

        // signal file descriptors
        Sysno::signalfd4 => sys_signalfd4(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2(),
            uctx.arg3() as _,
        ),

        // dummy fds
        Sysno::timerfd_create
        | Sysno::fanotify_init
        | Sysno::inotify_init1
        | Sysno::userfaultfd
        | Sysno::perf_event_open
        | Sysno::io_uring_setup
        | Sysno::bpf
        | Sysno::fsopen
        | Sysno::fspick
        | Sysno::open_tree
        | Sysno::memfd_secret => sys_dummy_fd(sysno),

        Sysno::timer_create | Sysno::timer_gettime | Sysno::timer_settime => Ok(0),

        _ => {
            warn!("Unimplemented syscall: {sysno}");
            Err(AxError::Unsupported)
        }
    };
    debug!("Syscall {sysno} return {result:?}");

    // wait4 must return to userspace to deliver an interrupting handler.
    // With SA_RESTART, save a context that re-executes the syscall after the
    // handler returns, keeping the original wait arguments intact.
    if sysno == Sysno::wait4 && result == Err(AxError::Interrupted) {
        let curr = axtask::current();
        let thr = curr.as_thread();
        let mut pending = thr.signal.pending();
        if let Some(signo) = pending.dequeue(&!thr.signal.blocked())
            && (thr.proc_data.signal.can_restart(signo)
                || thr.proc_data.signal.signal_ignored(signo))
        {
            let instruction_size = if cfg!(target_arch = "x86_64") { 2 } else { 4 };
            let syscall_ip = uctx.ip() - instruction_size;
            uctx.set_ip(syscall_ip);
            return;
        }
    }

    set_result(uctx, result);
}
