//! Nonblocking syscall completions in the single-CPU user-return loop.
//! A miss gives the ordinary handler the original, unmodified arguments.
use axerrno::AxError;
use axhal::uspace::UserContext;
use axio::SeekFrom;
use kernel_guard::NoPreemptIrqSave;
use linux_raw_sys::general::{FUTEX_WAIT, FUTEX_WAIT_PRIVATE, FUTEX_WAKE, FUTEX_WAKE_PRIVATE};
use syscalls::Sysno;

use super::{sys_getpid, sys_getppid, sys_gettid};
use crate::{
    file::{DescriptorFile, File, LocalRead, local_descriptor},
    mm::{read_resident_guarded, write_resident_guarded},
};

pub(crate) enum FastCall {
    Done(axerrno::AxResult<isize>),
    DeliverSignal(axerrno::AxResult<isize>),
    Wait(super::ReadEndpoint),
    YieldSocket(alloc::sync::Arc<crate::file::Socket>),
}

/// Only bounded, nonblocking operations are permitted here. None means
/// retry with IRQs enabled and no outstanding descriptor or waiter.
#[inline(never)]
pub(crate) fn try_irq_off(
    uctx: &mut UserContext, thr: &crate::task::Thread, guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<FastCall> {
    let nr = uctx.sysno();
    if nr == Sysno::sendto as usize || nr == Sysno::recvfrom as usize {
        if !(1..memory_addr::PAGE_SIZE_4K).contains(&uctx.arg2()) {
            return None;
        }
        return socket_io(&pin_socket(uctx, guard)?, uctx, guard, true);
    }
    if nr == Sysno::read as usize || nr == Sysno::write as usize {
        let fd = uctx.arg0() as i32;
        let buf = uctx.arg1() as *mut u8;
        let len = uctx.arg2();
        let mut reader = None;
        let mut socket = None;
        // SAFETY: UP only. No sleeping, wakeup or fault handling under the
        // fd borrow. A suspended operation owns the original endpoint.
        let action = unsafe { local_descriptor(fd, |file| {
            if let DescriptorFile::Pipe(pipe) = file {
                if !(1..=8).contains(&len) { return None; }
                if nr == Sysno::write as usize {
                    reader = pipe.write_irq_off(buf, len, guard)?;
                    return Some(FastCall::Done(Ok(len as isize)));
                }
                return match pipe.read_irq_off(buf, len, guard) {
                    Ok(LocalRead::Wait(pin)) => Some(FastCall::Wait(super::ReadEndpoint::Pipe(pin))),
                    Ok(LocalRead::Copied(n)) => Some(FastCall::Done(Ok(n as isize))),
                    Err(e) => Some(FastCall::Done(Err(e))),
                    _ => None,
                };
            }
            if let Some(regular) = file.as_file() {
                return scalar_io(regular, nr == Sysno::write as usize, buf, len, guard);
            }
            if let DescriptorFile::Other(file) = file {
                let page = memory_addr::PAGE_SIZE_4K;
                if ((1..page).contains(&len)
                    || (5 * page..16 * page).contains(&len)
                    || ((4 * page..=33 * page).contains(&len)
                        && (len | buf.addr()).is_multiple_of(page)))
                    && file.is::<crate::file::Socket>()
                {
                    socket = Some(file.clone());
                }
                return None;
            }
            None
        }) }?;
        if let Some(socket) = socket {
            let pin = socket.downcast_arc::<crate::file::Socket>().ok()?;
            if len >= memory_addr::PAGE_SIZE_4K {
                let write = nr == Sysno::write as usize;
                let page = memory_addr::PAGE_SIZE_4K;
                if (len | buf.addr()).is_multiple_of(page)
                    && crate::mm::check_access(buf.addr(), len).is_ok()
                    && let Some(result) = pin.0.try_staged_io(buf.addr(), len, write)
                {
                    return Some(FastCall::Done(result.map(|n| n as isize)));
                }
                let head = page - (buf.addr() & (page - 1));
                let user = crate::mm::ResidentBuffer::new(buf, head, guard)?;
                pin.0.try_udp_pages(buf.addr(), len, write, |chunk| {
                    if write { user.load(chunk) } else { user.store(chunk) }
                })?;
                return Some(FastCall::Done(Ok(len as isize)));
            }
            return socket_io(&pin, uctx, guard, true);
        }
        if let Some(task) = reader { axtask::handoff_pipe_reader(task, guard); }
        return action;
    }
    if nr == Sysno::getsockopt as usize || nr == Sysno::setsockopt as usize {
        return super::net::try_socket_option_irq_off(uctx, guard).map(FastCall::Done);
    }
    Some(FastCall::Done(if nr == Sysno::getppid as usize {
        sys_getppid()
    } else if nr == Sysno::getpid as usize {
        sys_getpid()
    } else if nr == Sysno::gettid as usize {
        sys_gettid()
    } else if nr == Sysno::kill as usize {
        let pid = uctx.arg0() as i32;
        let signo = uctx.arg1() as u32;
        let sender = thr.proc_data.proc.pid();
        if pid <= 0 || pid as u32 != sender || signo == 0 {
            return None;
        }
        let sig = starry_signal::Signo::from_repr(signo as u8)?;
        if thr.signal.signal_blocked(sig) {
            return None;
        }
        thr.signal.send_user_to_own_process(sig, sender);
        return Some(FastCall::DeliverSignal(Ok(0)));
    } else if nr == Sysno::tkill as usize || nr == Sysno::tgkill as usize {
        let (tgid, tid, signo) = if nr == Sysno::tkill as usize {
            (None, uctx.arg0() as i32, uctx.arg1() as u32)
        } else {
            (Some(uctx.arg0() as i32), uctx.arg1() as i32, uctx.arg2() as u32)
        };
        let sender = thr.proc_data.proc.pid();
        let curr_tid = axtask::current().id().as_u64() as i32;
        if tid != curr_tid || tgid.is_some_and(|p| p <= 0 || p as u32 != sender) || signo == 0 {
            return None;
        }
        let sig = starry_signal::Signo::from_repr(signo as u8)?;
        let info = starry_signal::SignalInfo::new_user(
            sig,
            linux_raw_sys::general::SI_TKILL,
            sender,
        );
        return Some(if thr.signal.send_signal(info) {
            FastCall::DeliverSignal(Ok(0))
        } else {
            FastCall::Done(Ok(0))
        });
    } else if nr == Sysno::rt_sigprocmask as usize {
        super::signal::try_rt_sigprocmask_irq_off(uctx, thr, guard)?
    } else if nr == Sysno::clock_gettime as usize {
        let now = super::time::system_clock(uctx.arg0() as u32)?;
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&now.as_secs().to_ne_bytes());
        bytes[8..].copy_from_slice(&u64::from(now.subsec_nanos()).to_ne_bytes());
        write_resident_guarded(uctx.arg1() as _, &bytes, guard).then_some(Ok(0))?
    } else if nr == Sysno::futex as usize {
        let addr = uctx.arg0();
        if addr & 3 != 0 { return None; }
        match uctx.arg1() as u32 {
            FUTEX_WAIT | FUTEX_WAIT_PRIVATE if uctx.arg3() == 0 => {
                let mut bytes = [0u8; 4];
                if !read_resident_guarded(addr as _, &mut bytes, guard)
                    || u32::from_ne_bytes(bytes) == uctx.arg2() as u32
                {
                    return None;
                }
                Err(AxError::WouldBlock)
            }
            FUTEX_WAKE_PRIVATE => {
                let woke = thr
                    .proc_data
                    .memory
                    .read()
                    .futex_table
                    .wake_irq_off(addr, uctx.arg2(), guard);
                Ok(woke as isize)
            }
            FUTEX_WAKE if !crate::task::has_shared_futex_tables() => {
                let woke = thr
                    .proc_data
                    .memory
                    .read()
                    .futex_table
                    .wake_irq_off(addr, uctx.arg2(), guard);
                Ok(woke as isize)
            }
            _ => return None,
        }
    } else if nr == Sysno::lseek as usize {
        // SAFETY: only try-locks and bounded resident copies are allowed.
        let n = unsafe { local_descriptor(uctx.arg0() as i32, |fd| {
            let file = fd.as_file()?;
            resident_seek(file, uctx)
        }) }??;
        Ok(n)
    } else {
        return None;
    }))
}

#[inline]
fn seek_from(uctx: &UserContext) -> Option<SeekFrom> {
    Some(match uctx.arg2() as i32 {
        0 => SeekFrom::Start(uctx.arg1() as _),
        1 => SeekFrom::Current(uctx.arg1() as _),
        2 => SeekFrom::End(uctx.arg1() as _),
        _ => return None,
    })
}

#[inline]
fn resident_seek(file: &File, uctx: &UserContext) -> Option<isize> {
    let pos = seek_from(uctx)?;
    if file.direct_memory() {
        file.inner().try_memory_seek(pos).map(|p| p as isize)
    } else {
        file.inner().try_cached_seek(pos).map(|p| p as isize)
    }
}

// Keep memory-backed files on their own path. Lazy or ephemeral handles
// can still use this probe after being opened, without resolving faults.
fn resident_file_io(file: &File, uctx: &UserContext, guard: &NoPreemptIrqSave) -> Option<usize> {
    if file.direct_memory() {
        if uctx.sysno() == Sysno::lseek as usize {
            return resident_seek(file, uctx).map(|n| n as usize);
        }
        if uctx.sysno() != Sysno::pread64 as usize { return None; }
        let buf = uctx.arg1() as *mut u8;
        let len = uctx.arg2();
        use memory_addr::PAGE_SIZE_4K;
        if len == 0 || len > PAGE_SIZE_4K - (buf.addr() & (PAGE_SIZE_4K - 1)) { return None; }
        let at = u64::try_from(uctx.arg3() as i64).ok()?;
        return file.inner().try_resident_memory_io_at(false, len, at, |off, dst| {
            crate::mm::write_resident_top_level(buf.wrapping_add(off), dst, guard)
        });
    }
    cached_file_io(&file.inner().resident()?, uctx, guard)
}

/// The caller passes only read, write, lseek, pread64 or pwrite64.
#[inline(always)]
pub(crate) fn cached_file_io(
    file: &axfs::ResidentFile<'_>, uctx: &UserContext, guard: &NoPreemptIrqSave,
) -> Option<usize> {
    let nr = uctx.sysno();
    if nr == Sysno::lseek as usize {
        return file.try_cached_seek(seek_from(uctx)?).map(|n| n as usize);
    }
    let buf = uctx.arg1() as *mut u8;
    let len = uctx.arg2();
    let user = crate::mm::ResidentBuffer::new(buf, len, guard)?;
    let at = if nr == Sysno::pread64 as usize || nr == Sysno::pwrite64 as usize {
        Some(u64::try_from(uctx.arg3() as i64).ok()?)
    } else { None };
    if nr == Sysno::write as usize || nr == Sysno::pwrite64 as usize {
        file.try_resident_write(len, at, |dst| user.load(dst))
    } else {
        file.try_resident_read(len, at, |src| user.store(src))
    }
}

/// Locked-once burst handler for read, write, lseek, pread64, pwrite64, and readv.
#[inline(always)]
pub(crate) fn cached_file_burst_io(
    burst: &mut axfs::ResidentFileBurst<'_>, uctx: &UserContext, guard: &NoPreemptIrqSave,
) -> Option<usize> {
    let nr = uctx.sysno();
    if nr == Sysno::lseek as usize {
        return burst.try_seek(seek_from(uctx)?).map(|n| n as usize);
    }
    if nr == Sysno::readv as usize {
        use crate::mm::{read_resident_words, write_resident_top_level, write_resident_words};
        use memory_addr::PAGE_SIZE_4K;
        let count = uctx.arg2();
        if !(1..=2).contains(&count) { return None; }
        let addr = uctx.arg1();
        let mut raw = [0usize; 4];
        // Keep both small array lengths constant so the four aligned
        // loads retain individual fault fixups without a variable loop.
        let size = count * 2 * core::mem::size_of::<usize>();
        let ok = if count == 2 {
            read_resident_words(addr as _, bytemuck::bytes_of_mut(&mut raw), guard)
        } else {
            read_resident_words(addr as _, bytemuck::cast_slice_mut(&mut raw[..2]), guard)
        };
        if !ok { return None; }
        let [first, n, second, m] = raw;
        let len = n.checked_add(m)?;
        if len == 0 || len > 4 * PAGE_SIZE_4K { return None; }
        if (n != 0 && (overlaps(addr, size, first, n) || first.checked_add(n).is_none()))
            || (m != 0 && (overlaps(addr, size, second, m) || second.checked_add(m).is_none()))
        {
            return None;
        }
        return burst.try_read_multi(len, |off, chunk| {
            if off >= n {
                return write_resident_top_level((second + (off - n)) as _, chunk, guard);
            }
            let dst = (first + off) as *mut u8;
            if chunk.len() <= n - off {
                return write_resident_top_level(dst, chunk, guard);
            }
            let (a, b) = chunk.split_at(n - off);
            write_resident_words(dst, a, guard) && write_resident_top_level(second as _, b, guard)
        });
    }
    if nr == Sysno::writev as usize {
        use crate::mm::read_resident_words;
        use memory_addr::PAGE_SIZE_4K;
        let count = uctx.arg2();
        if !(1..=2).contains(&count) { return None; }
        let addr = uctx.arg1();
        let mut raw = [0usize; 4];
        let size = count * 2 * core::mem::size_of::<usize>();
        let ok = if count == 2 {
            read_resident_words(addr as _, bytemuck::bytes_of_mut(&mut raw), guard)
        } else {
            read_resident_words(addr as _, bytemuck::cast_slice_mut(&mut raw[..2]), guard)
        };
        if !ok { return None; }
        let [first, n, second, m] = raw;
        if (n != 0 && (overlaps(addr, size, first, n) || first.checked_add(n).is_none()))
            || (m != 0 && (overlaps(addr, size, second, m) || second.checked_add(m).is_none()))
        {
            return None;
        }
        let (base, len) = if n == 0 && m > 0 {
            (second, m)
        } else if m == 0 && n > 0 {
            (first, n)
        } else {
            return None;
        };
        if len > PAGE_SIZE_4K { return None; }
        let user = crate::mm::ResidentBuffer::new(base as *mut u8, len, guard)?;
        return burst.try_write(len, None, |dst| user.load(dst));
    }
    let buf = uctx.arg1() as *mut u8;
    let len = uctx.arg2();
    let user = crate::mm::ResidentBuffer::new(buf, len, guard)?;
    let at = if nr == Sysno::pread64 as usize || nr == Sysno::pwrite64 as usize {
        Some(u64::try_from(uctx.arg3() as i64).ok()?)
    } else { None };
    if nr == Sysno::write as usize || nr == Sysno::pwrite64 as usize {
        burst.try_write(len, at, |dst| user.load(dst))
    } else {
        burst.try_read(len, at, |src| user.store(src))
    }
}

// Called after the fd borrow ends. The IP layer only tries queue locks and
// receives commit only after copying the payload and optional source address.
pub(crate) fn pin_socket(
    uctx: &UserContext, _guard: &NoPreemptIrqSave,
) -> Option<alloc::sync::Arc<crate::file::Socket>> {
    if !axtask::SINGLE_CPU { return None; }
    // SAFETY: pin the socket under the UP guard. The descriptor borrow
    // ends before a receiver can be made runnable.
    let file = unsafe {
        local_descriptor(uctx.arg0() as i32, |fd| match fd {
            DescriptorFile::Other(file) => Some(file.clone()),
            _ => None,
        })
    }??;
    file.downcast_arc().ok()
}

#[derive(Clone, Copy)]
pub(crate) struct ShortRecvReq {
    pub(crate) fd: i32,
    pub(crate) buf: *mut u8,
    pub(crate) len: usize,
    pub(crate) addr: usize,
    pub(crate) addrlen: usize,
    pub(crate) flags: axnet::RecvFlags,
}

#[derive(Clone, Copy)]
pub(crate) enum ShortIoResult {
    Done(isize),
    Park,
    Yield,
    Miss,
}

/// Fast nonblocking short-message socket I/O for `ShortSocketSession`.
/// Never clones `Arc<Socket>`. Writes `out_req` only on `Park` or `Yield`.
#[inline]
pub(crate) fn short_socket_io(
    sock: &crate::file::Socket,
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
    out_req: &mut core::mem::MaybeUninit<ShortRecvReq>,
) -> ShortIoResult {
    use core::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use linux_raw_sys::net::{AF_INET, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK, MSG_TRUNC};

    let socket = &sock.0;
    let nr = uctx.sysno();
    let ptr = uctx.arg1() as *mut u8;
    let len = uctx.arg2();
    let Some(user) = crate::mm::ResidentBuffer::bounded(ptr, len, guard) else {
        return ShortIoResult::Miss;
    };
    let addressed = nr == Sysno::sendto as usize || nr == Sysno::recvfrom as usize;
    let flags = if addressed { uctx.arg3() as u32 } else { 0 };
    let addr = if addressed { uctx.arg4() } else { 0 };
    let nonblock = flags & MSG_DONTWAIT != 0;
    if nr == Sysno::sendto as usize || nr == Sysno::write as usize {
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL) != 0 {
            return ShortIoResult::Miss;
        }
        let dest = if addr != 0 && uctx.arg5() != 0 {
            let mut raw = [0; 16];
            if uctx.arg5() != raw.len()
                || !crate::mm::read_resident_words(addr as _, &mut raw, guard)
                || u16::from_ne_bytes([raw[0], raw[1]]) as u32 != AF_INET
            {
                return ShortIoResult::Miss;
            }
            Some(SocketAddrV4::new(
                Ipv4Addr::new(raw[4], raw[5], raw[6], raw[7]),
                u16::from_be_bytes([raw[2], raw[3]]),
            ))
        } else {
            None
        };
        let Some(res) = socket.try_send_loopback(len, dest, nonblock, |dst| user.load(dst)) else {
            return ShortIoResult::Miss;
        };
        return ShortIoResult::Done(match res {
            Ok(n) => n as isize,
            Err(e) => -axerrno::LinuxError::from(e).code() as isize,
        });
    }
    if flags & !(MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT) != 0 {
        return ShortIoResult::Miss;
    }
    let mut opts = axnet::RecvFlags::empty();
    opts.set(axnet::RecvFlags::PEEK, flags & MSG_PEEK != 0);
    opts.set(axnet::RecvFlags::TRUNCATE, flags & MSG_TRUNC != 0);
    opts.set(axnet::RecvFlags::DONTWAIT, nonblock);
    let addrlen = uctx.arg5();
    if addr != 0 {
        let mut cap = [0; 4];
        if !crate::mm::read_resident_top_level(addrlen as _, &mut cap, guard)
            || u32::from_ne_bytes(cap) < 16
            || overlaps(addrlen, 4, addr, 16)
            || overlaps(addrlen, 4, ptr as usize, len)
            || overlaps(addr, 16, ptr as usize, len)
        {
            return ShortIoResult::Miss;
        }
    }
    let copy = |data: &[u8], peer: SocketAddr| {
        let SocketAddr::V4(peer) = peer else { return false };
        if !data.is_empty() && !user.store(data) {
            return false;
        }
        if addr == 0 {
            return true;
        }
        let mut raw = [0; 16];
        raw[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
        raw[2..4].copy_from_slice(&peer.port().to_be_bytes());
        raw[4..8].copy_from_slice(&peer.ip().octets());
        crate::mm::write_resident_words(addr as _, &raw, guard)
            && crate::mm::write_resident_top_level(addrlen as _, &16u32.to_ne_bytes(), guard)
    };
    // SAFETY: Caller moves the pinned socket into PendingRead on Park under
    // the UP IRQ-off guard, and never installs a second registration.
    let Some(read) = (unsafe { socket.try_recv_or_reserve_loopback(len, opts, true, copy) }) else {
        return ShortIoResult::Miss;
    };
    match read {
        axnet::LoopbackRead::Done(res) => ShortIoResult::Done(match res {
            Ok(n) => n as isize,
            Err(e) => -axerrno::LinuxError::from(e).code() as isize,
        }),
        axnet::LoopbackRead::Park => {
            out_req.write(ShortRecvReq {
                fd: uctx.arg0() as i32,
                buf: ptr,
                len,
                addr,
                addrlen,
                flags: opts,
            });
            ShortIoResult::Park
        }
        axnet::LoopbackRead::Retry => {
            out_req.write(ShortRecvReq {
                fd: uctx.arg0() as i32,
                buf: ptr,
                len,
                addr,
                addrlen,
                flags: opts,
            });
            ShortIoResult::Yield
        }
    }
}

/// Complete a previously validated short-message receive after Park or Yield.
/// Always revalidates user buffer residency and `addrlen` without re-decoding
/// syscall arguments or repeating overlap checks.
#[inline]
pub(crate) fn complete_short_recv(
    sock: &crate::file::Socket,
    req: &ShortRecvReq,
    guard: &NoPreemptIrqSave,
) -> Option<usize> {
    use core::net::SocketAddr;
    use linux_raw_sys::net::AF_INET;

    let user = crate::mm::ResidentBuffer::bounded(req.buf, req.len, guard)?;
    if req.addr != 0 {
        let mut cap = [0; 4];
        if !crate::mm::read_resident_top_level(req.addrlen as _, &mut cap, guard)
            || u32::from_ne_bytes(cap) < 16
        {
            return None;
        }
    }
    let copy = |data: &[u8], peer: SocketAddr| {
        let SocketAddr::V4(peer) = peer else { return false };
        if !data.is_empty() && !user.store(data) {
            return false;
        }
        if req.addr == 0 {
            return true;
        }
        let mut raw = [0; 16];
        raw[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
        raw[2..4].copy_from_slice(&peer.port().to_be_bytes());
        raw[4..8].copy_from_slice(&peer.ip().octets());
        crate::mm::write_resident_words(req.addr as _, &raw, guard)
            && crate::mm::write_resident_top_level(req.addrlen as _, &16u32.to_ne_bytes(), guard)
    };
    // SAFETY: may_park is false; never installs a waiter.
    match unsafe { sock.0.try_recv_or_reserve_loopback(req.len, req.flags, false, copy) }? {
        axnet::LoopbackRead::Done(Ok(n)) => Some(n),
        _ => None,
    }
}

pub(crate) fn socket_io(
    pin: &alloc::sync::Arc<crate::file::Socket>,
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
    may_park: bool,
) -> Option<FastCall> {
    resident_socket_io(pin, uctx, guard, may_park.then_some(pin))
}

// Use the same address and payload checks for a borrowed descriptor and
// for a pinned socket. Only a pinned caller may transfer a wait registration.
#[inline]
fn resident_socket_io(
    sock: &crate::file::Socket,
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
    wait_pin: Option<&alloc::sync::Arc<crate::file::Socket>>,
) -> Option<FastCall> {
    use core::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use linux_raw_sys::net::{AF_INET, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK, MSG_TRUNC};

    let socket = &sock.0;
    let nr = uctx.sysno();
    let ptr = uctx.arg1() as *mut u8;
    let len = uctx.arg2();
    // Recheck on resume. Never carry a user reference across a park, and
    // leave queue state intact if either page needs a fault. The ordinary
    // handler retries from the same message, including a partial copyout.
    let user = crate::mm::ResidentBuffer::bounded(ptr, len, guard)?;
    let addressed = nr == Sysno::sendto as usize || nr == Sysno::recvfrom as usize;
    let flags = if addressed { uctx.arg3() as u32 } else { 0 };
    let addr = if addressed { uctx.arg4() } else { 0 };
    let nonblock = flags & MSG_DONTWAIT != 0;
    let result = if nr == Sysno::sendto as usize || nr == Sysno::write as usize {
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL) != 0 {
            return None;
        }
        // Like the payload, the address and length are copied at the
        // top-level, IRQ-off syscall boundary. For aligned sockaddr_in
        // this checks both words with the normal fault fixups.
        let dest = if addr != 0 && uctx.arg5() != 0 {
            let mut raw = [0; 16];
            if uctx.arg5() != raw.len()
                || !crate::mm::read_resident_words(addr as _, &mut raw, guard)
                || u16::from_ne_bytes([raw[0], raw[1]]) as u32 != AF_INET
            {
                return None;
            }
            Some(SocketAddrV4::new(
                Ipv4Addr::new(raw[4], raw[5], raw[6], raw[7]),
                u16::from_be_bytes([raw[2], raw[3]]),
            ))
        } else {
            None
        };
        socket.try_send_loopback(len, dest, nonblock, |dst| user.load(dst))?
    } else {
        if flags & !(MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT) != 0 {
            return None;
        }
        let mut opts = axnet::RecvFlags::empty();
        opts.set(axnet::RecvFlags::PEEK, flags & MSG_PEEK != 0);
        opts.set(axnet::RecvFlags::TRUNCATE, flags & MSG_TRUNC != 0);
        opts.set(axnet::RecvFlags::DONTWAIT, nonblock);
        let addrlen = uctx.arg5();
        if addr != 0 {
            let mut cap = [0; 4];
            if !crate::mm::read_resident_top_level(addrlen as _, &mut cap, guard)
                || u32::from_ne_bytes(cap) < 16
                || overlaps(addrlen, 4, addr, 16)
                || overlaps(addrlen, 4, ptr as usize, len)
                || overlaps(addr, 16, ptr as usize, len)
            {
                return None;
            }
        }
        let copy = |data: &[u8], peer: SocketAddr| {
            let SocketAddr::V4(peer) = peer else { return false };
            if !data.is_empty() && !user.store(data) {
                return false;
            }
            if addr == 0 {
                return true;
            }
            let mut raw = [0; 16];
            raw[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
            raw[2..4].copy_from_slice(&peer.port().to_be_bytes());
            raw[4..8].copy_from_slice(&peer.ip().octets());
            crate::mm::write_resident_words(addr as _, &raw, guard)
                && crate::mm::write_resident_top_level(addrlen as _, &16u32.to_ne_bytes(), guard)
        };
        // SAFETY: Park transfers this pinned socket to PendingRead under
        // the caller's UP guard. Neither the retry nor the resume path can
        // install a second registration.
        match unsafe { socket.try_recv_or_reserve_loopback(len, opts, wait_pin.is_some(), copy) }? {
            axnet::LoopbackRead::Done(result) => result,
            axnet::LoopbackRead::Park => {
                return Some(FastCall::Wait(super::ReadEndpoint::Socket(
                    wait_pin.expect("only pinned reads can park").clone(),
                )));
            }
            axnet::LoopbackRead::Retry => {
                return Some(FastCall::YieldSocket(wait_pin.expect("pinned read retry").clone()));
            }
        }
    };
    Some(FastCall::Done(result.map(|n| n as isize)))
}

fn overlaps(a: usize, n: usize, b: usize, m: usize) -> bool {
    a < b.saturating_add(m) && b < a.saturating_add(n)
}

#[inline]
fn scalar_io(
    file: &File, write: bool, buf: *mut u8, len: usize, guard: &NoPreemptIrqSave,
) -> Option<FastCall> {
    let result = if file.direct_memory() {
        let count = file.inner().try_resident_memory_io(write, len, |off, bytes| {
            let ptr = buf.wrapping_add(off);
            if write { read_resident_guarded(ptr, bytes, guard) }
            else { write_resident_guarded(ptr, bytes, guard) }
        })?;
        crate::profile::memory_io();
        Ok(count)
    } else if let Some(count) = file.inner().try_resident_cached_io(write, len, None, |off, bytes| {
        let ptr = buf.wrapping_add(off);
        if write { read_resident_guarded(ptr, bytes, guard) }
        else { write_resident_guarded(ptr, bytes, guard) }
    }) {
        Ok(count)
    } else if write {
        file.discard(buf, len)?
    } else {
        file.read_device(buf, len, guard)?
    };
    Some(FastCall::Done(result.map(|n| n as isize)))
}

/// Locked-once read/write/short-writev on a `DirectMemBurst` using trap
/// register arguments directly (avoids reloading from `UserContext`).
#[inline]
pub(crate) fn direct_mem_burst_io_args(
    burst: &mut axfs::DirectMemBurst<'_>,
    nr: usize,
    arg1: usize,
    arg2: usize,
    guard: &NoPreemptIrqSave,
) -> Option<usize> {
    use crate::mm::{read_resident_top_level, read_resident_words, write_resident_top_level};
    use memory_addr::PAGE_SIZE_4K;

    if nr == Sysno::read as usize {
        if let Some((dst, end)) = burst.single_run(false, arg2) {
            let n = dst.len();
            if !write_resident_top_level(arg1 as *mut u8, dst, guard) {
                return None;
            }
            burst.commit_single_run(false, end);
            crate::profile::memory_io();
            return Some(n);
        }
        let buf = arg1 as *mut u8;
        let len = arg2;
        let count = burst.io(false, len, |off, bytes| {
            write_resident_top_level(buf.wrapping_add(off), bytes, guard)
        })?;
        crate::profile::memory_io();
        return Some(count);
    }
    if nr == Sysno::write as usize {
        if let Some((dst, end)) = burst.single_run(true, arg2) {
            let n = dst.len();
            if !read_resident_top_level(arg1 as *const u8, dst, guard) {
                return None;
            }
            burst.commit_single_run(true, end);
            crate::profile::memory_io();
            return Some(n);
        }
        let buf = arg1 as *const u8;
        let len = arg2;
        let count = burst.io(true, len, |off, bytes| {
            read_resident_top_level(buf.wrapping_add(off), bytes, guard)
        })?;
        crate::profile::memory_io();
        return Some(count);
    }
    if nr != Sysno::writev as usize {
        return None;
    }
    let count = arg2;
    if !(1..=2).contains(&count) {
        return None;
    }
    let addr = arg1;
    let [first, n, second, m] = if count == 2 {
        crate::mm::read_resident_iov2(addr, guard)?
    } else {
        let mut raw = [0usize; 4];
        let bytes = bytemuck::cast_slice_mut::<usize, u8>(&mut raw[..2]);
        if !read_resident_words(addr as _, bytes, guard) {
            return None;
        }
        raw
    };
    let len = n.checked_add(m)?;
    if len == 0 || len > 4 * PAGE_SIZE_4K {
        return None;
    }
    if n == 0 || m == 0 || first.checked_add(n)? == second {
        let base = if n == 0 { second } else { first };
        if len > PAGE_SIZE_4K - (base & (PAGE_SIZE_4K - 1)) {
            return None;
        }
        if let Some((dst, end)) = burst.single_run(true, len) {
            if !read_resident_top_level(base as *const u8, dst, guard) {
                return None;
            }
            burst.commit_single_run(true, end);
            crate::profile::memory_io();
            return Some(len);
        }
        let written = burst.io(true, len, |off, dst| {
            read_resident_top_level((base as *const u8).wrapping_add(off), dst, guard)
        })?;
        crate::profile::memory_io();
        return Some(written);
    }
    if m <= size_of::<usize>() {
        if let Some((dst, end)) = burst.single_run(true, len) {
            if !read_resident_top_level(first as *const u8, &mut dst[..n], guard)
                || !read_resident_top_level(second as *const u8, &mut dst[n..n + m], guard)
            {
                return None;
            }
            burst.commit_single_run(true, end);
            crate::profile::memory_io();
            return Some(len);
        }
        let mut word = [0u8; size_of::<usize>()];
        let trailer = word.get_mut(..m)?;
        if !read_resident_top_level(second as _, trailer, guard) {
            return None;
        }
        let written = burst.io(true, len, |off, dst| {
            let (head, tail) = dst.split_at_mut(n.saturating_sub(off).min(dst.len()));
            if !head.is_empty() && !read_resident_top_level((first + off) as _, head, guard) {
                return false;
            }
            let start = off.saturating_sub(n);
            tail.copy_from_slice(&trailer[start..start + tail.len()]);
            true
        })?;
        crate::profile::memory_io();
        return Some(written);
    }
    None
}

/// Locked-once read/write/short-writev on a `DirectMemBurst`.
#[inline]
pub(crate) fn direct_mem_burst_io(
    burst: &mut axfs::DirectMemBurst<'_>,
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
) -> Option<usize> {
    direct_mem_burst_io_args(burst, uctx.sysno(), uctx.arg1(), uctx.arg2(), guard)
}

/// Direct nonblocking read/write/short-writev on an already-resolved
/// `DirectMemFile` open description. Skips repeated descriptor lookups
/// and generic syscall dispatch inside `run_direct_mem_calls`.
#[inline]
pub(crate) fn direct_mem_file_io(
    file: &File, uctx: &UserContext, guard: &NoPreemptIrqSave,
) -> Option<usize> {
    use crate::mm::{read_resident_top_level, read_resident_words, write_resident_top_level};
    use memory_addr::PAGE_SIZE_4K;

    let nr = uctx.sysno();
    if nr == Sysno::read as usize {
        let buf = uctx.arg1() as *mut u8;
        let len = uctx.arg2();
        let count = file.inner().try_resident_memory_io(false, len, |off, bytes| {
            write_resident_top_level(buf.wrapping_add(off), bytes, guard)
        })?;
        crate::profile::memory_io();
        return Some(count);
    }
    if nr == Sysno::write as usize {
        let buf = uctx.arg1() as *const u8;
        let len = uctx.arg2();
        let count = file.inner().try_resident_memory_io(true, len, |off, bytes| {
            read_resident_top_level(buf.wrapping_add(off), bytes, guard)
        })?;
        crate::profile::memory_io();
        return Some(count);
    }
    if nr != Sysno::writev as usize {
        return None;
    }
    let count = uctx.arg2();
    if !(1..=2).contains(&count) {
        return None;
    }
    let addr = uctx.arg1();
    let mut raw = [0usize; 4];
    let bytes = bytemuck::cast_slice_mut::<usize, u8>(&mut raw[..2 * count]);
    if !read_resident_words(addr as _, bytes, guard) {
        return None;
    }
    let [first, n, second, m] = raw;
    let len = n.checked_add(m)?;
    if len == 0 || len > 4 * PAGE_SIZE_4K {
        return None;
    }
    if n == 0 || m == 0 || first.checked_add(n)? == second {
        let base = if n == 0 { second } else { first };
        if len > PAGE_SIZE_4K - (base & (PAGE_SIZE_4K - 1)) {
            return None;
        }
        let written = file.inner().try_resident_memory_io(true, len, |off, dst| {
            read_resident_top_level((base as *const u8).wrapping_add(off), dst, guard)
        })?;
        crate::profile::memory_io();
        return Some(written);
    }
    if m <= size_of::<usize>() {
        let mut word = [0u8; size_of::<usize>()];
        let trailer = word.get_mut(..m)?;
        if !read_resident_top_level(second as _, trailer, guard) {
            return None;
        }
        let written = file.inner().try_resident_memory_io(true, len, |off, dst| {
            let (head, tail) = dst.split_at_mut(n.saturating_sub(off).min(dst.len()));
            if !head.is_empty() && !read_resident_top_level((first + off) as _, head, guard) {
                return false;
            }
            let start = off.saturating_sub(n);
            tail.copy_from_slice(&trailer[start..start + tail.len()]);
            true
        })?;
        crate::profile::memory_io();
        return Some(written);
    }
    None
}

// Snapshot a short trailer in a machine word. A failed user load cannot
// expose a partial append: direct memory files publish EOF and the cursor
// only after every chunk has been copied.
#[inline(never)]
fn append_word_tail(
    fd: i32, first: usize, n: usize, second: usize, m: usize, guard: &NoPreemptIrqSave,
) -> Option<isize> {
    use crate::mm::read_resident_top_level;

    let mut word = [0u8; size_of::<usize>()];
    let trailer = word.get_mut(..m)?;
    // SAFETY: only borrow a ready file. No allocation or page resolution
    // while the UP guard and descriptor borrow are live.
    unsafe { local_descriptor(fd, |desc| {
        let file = desc.as_file()?;
        if !file.direct_memory() || !read_resident_top_level(second as _, trailer, guard) {
            return None;
        }
        let written = file.inner().try_resident_memory_io(true, n + m, |off, dst| {
            let (head, tail) = dst.split_at_mut(n.saturating_sub(off).min(dst.len()));
            if !head.is_empty() && !read_resident_top_level((first + off) as _, head, guard) {
                return false;
            }
            let start = off.saturating_sub(n);
            tail.copy_from_slice(&trailer[start..start + tail.len()]);
            true
        })?;
        crate::profile::memory_io();
        Some(written as isize)
    }) }?
}

// Short vectors are snapshotted once, with no user references surviving
// the return to the ordinary handler. Never fault in pages or promote an
// ephemeral file while borrowing a descriptor.
#[inline(never)]
fn resident_vector_io(uctx: &UserContext, guard: &NoPreemptIrqSave) -> Option<isize> {
    use crate::mm::{read_resident_top_level, read_resident_words, write_resident_top_level, write_resident_words};
    use memory_addr::PAGE_SIZE_4K;

    let count = uctx.arg2();
    if !(1..=2).contains(&count) { return None; }
    let addr = uctx.arg1();
    let mut raw = [0usize; 4];
    let bytes = bytemuck::cast_slice_mut::<usize, u8>(&mut raw[..2 * count]);
    let size = bytes.len();
    if !read_resident_words(addr as _, bytes, guard) { return None; }
    let [first, n, second, m] = raw;
    // Reject negative iov_len values, wraparound, and large requests.
    let len = n.checked_add(m)?;
    if len == 0 || len > 4 * PAGE_SIZE_4K { return None; }
    let fd = uctx.arg0() as i32;
    if uctx.sysno() == Sysno::writev as usize {
        // Coalesce only adjacent pieces, ignoring empty entries. One
        // source page guarantees that an inaccessible source fails on
        // the first load, before any byte in the file cache is changed.
        let base = if n == 0 {
            second
        } else if m == 0 || first.checked_add(n)? == second {
            first
        } else if m <= size_of::<usize>() {
            return append_word_tail(fd, first, n, second, m, guard);
        } else {
            return None;
        };
        if len > PAGE_SIZE_4K - (base & (PAGE_SIZE_4K - 1)) { return None; }
        let write = |file: &File| {
            if file.direct_memory() {
                let written = file.inner().try_resident_memory_io(true, len, |off, dst| {
                    read_resident_top_level((base as *const u8).wrapping_add(off), dst, guard)
                })?;
                crate::profile::memory_io();
                return Some(written);
            }
            file.inner().try_resident_write(len, None, |dst| {
                read_resident_top_level(base as _, dst, guard)
            })
        };
        // SAFETY: a ready file can only try-lock, never initialize a slot.
        let written = unsafe { local_descriptor(fd, |desc| match desc {
            DescriptorFile::Fs(file) => write(file),
            DescriptorFile::Other(file) => write(file.downcast_ref::<File>()?),
            DescriptorFile::Ephemeral(slot) => slot.try_write_irq_off(write, |_| None),
            _ => None,
        }) }??;
        return Some(written as isize);
    }

    // A read miss can be retried using the original iovec. Keep the
    // descriptor array intact and do not allow wrapping vector offsets.
    if (n != 0 && (overlaps(addr, size, first, n) || first.checked_add(n).is_none()))
        || (m != 0 && (overlaps(addr, size, second, m) || second.checked_add(m).is_none()))
    {
        return None;
    }
    let copy = |off: usize, chunk: &mut [u8]| {
        if off >= n {
            return write_resident_top_level((second + (off - n)) as _, chunk, guard);
        }
        let dst = (first + off) as *mut u8;
        if chunk.len() <= n - off {
            return write_resident_top_level(dst, chunk, guard);
        }
        let (a, b) = chunk.split_at(n - off);
        write_resident_words(dst, a, guard) && write_resident_top_level(second as _, b, guard)
    };
    // SAFETY: the UP guard spans the borrow and all fault-protected
    // copies. A cache miss leaves the shared position unchanged.
    let read = unsafe { local_descriptor(fd, |desc| {
        let file = desc.as_file()?;
        if file.direct_memory() {
            let read = file.inner().try_resident_memory_io(false, len, copy)?;
            crate::profile::memory_io();
            Some(read)
        } else {
            file.inner().try_resident_cached_io(false, len, None, copy)
        }
    }) }??;
    Some(read as isize)
}

/// Per-task cache of resolved `pselect6` socket entries, keyed by `FileTable`
/// pointer, `generation`, and requested `(r_bits, w_bits)`. Only dereferenced
/// under `SINGLE_CPU && !irqs_enabled()` while the table generation matches.
#[derive(Clone, Copy)]
pub(crate) struct SelectCache {
    table_ptr: usize,
    generation: u64,
    r_bits: u64,
    w_bits: u64,
    fixed: u64,
    count: u8,
    entries: [(u8, *const crate::file::Socket); 16],
}

impl SelectCache {
    pub(crate) const fn new() -> Self {
        Self {
            table_ptr: 0,
            generation: 0,
            r_bits: 0,
            w_bits: 0,
            fixed: 0,
            count: 0,
            entries: [(0, core::ptr::null()); 16],
        }
    }
}

/// Fast `pselect6` using the caller's per-task `SelectCache` to skip repeated
/// `fd_set` bit scanning and `downcast_ref::<Socket>()` while still probing
/// live readiness via `try_select`.
#[inline]
pub(crate) fn try_pselect6_cached_irq_off(
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
    cache: &mut SelectCache,
) -> Option<axerrno::AxResult<isize>> {
    try_pselect6_inner(uctx, guard, Some(cache))
}

// Simultaneous read/write sets fitting one native word. Probe under
// one table borrow, without cloning files or invoking device callbacks.
#[inline(never)]
fn select_words(
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
    zero_timeout: bool,
    cache: Option<&mut SelectCache>,
) -> Option<axerrno::AxResult<isize>> {
    use crate::mm::{read_resident_words, write_resident_words};
    let (rd, wr) = (uctx.arg1(), uctx.arg2());
    if (rd | wr) & 7 != 0 || rd == wr { return None; }
    let load = |ptr: usize| {
        let mut buf = [0; 8];
        read_resident_words(ptr as _, &mut buf, guard).then(|| u64::from_ne_bytes(buf))
    };
    let (r, w) = (load(rd)?, load(wr)?);
    let mask = u64::MAX >> (64 - uctx.arg0());
    let req_r = r & mask;
    let req_w = w & mask;
    // SAFETY: interrupts and preemption are disabled on the single CPU.
    // No reference escapes. Socket probes only try locks, never wait.
    let (read, write, ready) = unsafe {
        crate::file::with_local_files(|table| {
            let tptr = table as *const _ as usize;
            let tgen = table.generation();
            if let Some(c) = cache.as_ref()
                && c.count != 0
                && c.table_ptr == tptr
                && c.generation == tgen
                && c.r_bits == req_r
                && c.w_bits == req_w
            {
                let mut read = req_r & c.fixed;
                let mut write = req_w & c.fixed;
                let mut ready = if (read | write) == 0 {
                    0
                } else {
                    (read.count_ones() + write.count_ones()) as isize
                };
                for &(fd, sock_ptr) in &c.entries[..c.count as usize] {
                    let bit = 1u64 << fd;
                    let socket = &*sock_ptr;
                    let (a, b) = socket.0.try_select(req_r & bit != 0, req_w & bit != 0)?;
                    ready += a as isize + b as isize;
                    if a { read |= bit; }
                    if b { write |= bit; }
                }
                return Some((read, write, ready));
            }
            let fixed = u64::from_ne_bytes(table.always_ready().as_bytes()[..8].try_into().unwrap());
            let mut read = req_r & fixed;
            let mut write = req_w & fixed;
            // Dynamic bits are disjoint from the fixed sets and from one
            // another. Count both readiness directions as we probe them,
            // avoiding two software popcounts on socket-only fd sets.
            let mut ready = if (read | write) == 0 { 0 } else {
                (read.count_ones() + write.count_ones()) as isize
            };
            let mut bits = (req_r | req_w) & !fixed;
            let mut budget = 16;
            let mut entries = [(0u8, core::ptr::null::<crate::file::Socket>()); 16];
            let mut n = 0usize;
            while bits != 0 {
                if budget == 0 { return None; }
                budget -= 1;
                let i = bits.trailing_zeros() as usize;
                let bit = bits & bits.wrapping_neg();
                bits &= bits - 1;
                let DescriptorFile::Other(file) = &table.get(i)?.inner else { return None };
                let socket = file.downcast_ref::<crate::file::Socket>()?;
                entries[n] = (i as u8, socket as *const crate::file::Socket);
                n += 1;
                let (a, b) = socket.0.try_select(req_r & bit != 0, req_w & bit != 0)?;
                ready += a as isize + b as isize;
                if a { read |= bit; }
                if b { write |= bit; }
            }
            if let Some(c) = cache && n != 0 {
                c.table_ptr = tptr;
                c.generation = tgen;
                c.r_bits = req_r;
                c.w_bits = req_w;
                c.fixed = fixed;
                c.count = n as u8;
                c.entries[..n].copy_from_slice(&entries[..n]);
            }
            Some((read, write, ready))
        })
    }??;
    if (read | write) == 0 && !zero_timeout { return None; }
    // Ensure a fault on the second store cannot leave the first mask mutated.
    let store = |ptr: usize, bits: u64| write_resident_words(ptr as _, &bits.to_ne_bytes(), guard);
    let ok = if r == read {
        store(rd, read) && store(wr, write)
    } else if w == write {
        store(wr, write) && store(rd, read)
    } else if (rd >> 12) == (wr >> 12) {
        store(rd, read) && store(wr, write)
    } else {
        store(rd, r) && store(wr, w) && store(rd, read) && store(wr, write)
    };
    ok.then_some(Ok(ready))
}

// Single or dual resident read/write sets. Dynamic descriptors only probe
// sockets with try-locks, never blocking or invoking device callbacks.
fn try_pselect6_irq_off(
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
) -> Option<axerrno::AxResult<isize>> {
    try_pselect6_inner(uctx, guard, None)
}

fn try_pselect6_inner(
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
    cache: Option<&mut SelectCache>,
) -> Option<axerrno::AxResult<isize>> {
    let nfds = uctx.arg0();
    if !(1..=128).contains(&nfds) || uctx.arg3() != 0 {
        return None;
    }
    let ptr = match (uctx.arg1(), uctx.arg2()) {
        (0, p) | (p, 0) if p != 0 => p,
        (r, w) if nfds <= 64 && r != 0 && w != 0 => 0,
        _ => return None,
    };
    let bytes = nfds.div_ceil(64) * 8;
    if (ptr & 4095) + bytes > 4096 {
        return None;
    }
    let mut zero_timeout = false;
    if uctx.arg4() != 0 {
        let mut timeout = [0u8; 16];
        if !crate::mm::read_resident_words(uctx.arg4() as _, &mut timeout, guard) {
            return None;
        }
        let sec = i64::from_ne_bytes(timeout[..8].try_into().unwrap());
        let nsec = u64::from_ne_bytes(timeout[8..].try_into().unwrap());
        if sec < 0 || nsec >= 1_000_000_000 {
            return None;
        }
        zero_timeout = sec == 0 && nsec == 0;
    }
    if uctx.arg5() != 0 {
        let mut mask = [0u8; 16];
        if !crate::mm::read_resident_words(uctx.arg5() as _, &mut mask, guard)
            || usize::from_ne_bytes(mask[..8].try_into().unwrap()) != 0
            || super::signal::check_sigset_size(usize::from_ne_bytes(mask[8..].try_into().unwrap())).is_err()
        {
            return None;
        }
    }
    if ptr == 0 { return select_words(uctx, guard, zero_timeout, cache); }
    let is_read = uctx.arg1() != 0;
    let mut set = [0u8; 16];
    if !crate::mm::read_resident_words(ptr as _, &mut set[..bytes], guard) {
        return None;
    }
    let bits = u128::from_ne_bytes(set) & (u128::MAX >> (128 - nfds));
    if bits == 0 {
        return zero_timeout.then_some(Ok(0));
    }
    // SAFETY: UP with interrupts disabled. Only borrow the existing table
    // and probe sockets with try-locks.
    let ready = unsafe {
        crate::file::with_local_files(|table| {
            let tptr = table as *const _ as usize;
            let tgen = table.generation();
            let req_r = if is_read { bits as u64 } else { 0 };
            let req_w = if !is_read { bits as u64 } else { 0 };
            if nfds <= 64
                && let Some(c) = cache.as_ref()
                && c.count != 0
                && c.table_ptr == tptr
                && c.generation == tgen
                && c.r_bits == req_r
                && c.w_bits == req_w
            {
                let mut ready = (bits as u64) & c.fixed;
                for &(fd, sock_ptr) in &c.entries[..c.count as usize] {
                    let socket = &*sock_ptr;
                    let (a, b) = socket.0.try_select(is_read, !is_read)?;
                    if (is_read && a) || (!is_read && b) {
                        ready |= 1u64 << fd;
                    }
                }
                return Some(ready as u128);
            }
            let fixed = u128::from_ne_bytes(table.always_ready().as_bytes()[..16].try_into().unwrap());
            let mut ready = bits & fixed;
            let dyn_bits = bits & !fixed;
            if dyn_bits != 0 {
                if nfds > 64 { return None; }
                let mut rem = dyn_bits as u64;
                let mut budget = 16;
                let mut entries = [(0u8, core::ptr::null::<crate::file::Socket>()); 16];
                let mut n = 0usize;
                while rem != 0 {
                    if budget == 0 { return None; }
                    budget -= 1;
                    let i = rem.trailing_zeros() as usize;
                    let bit = 1u64 << i;
                    rem &= rem - 1;
                    let DescriptorFile::Other(file) = &table.get(i)?.inner else { return None };
                    let socket = file.downcast_ref::<crate::file::Socket>()?;
                    entries[n] = (i as u8, socket as *const crate::file::Socket);
                    n += 1;
                    let (a, b) = socket.0.try_select(is_read, !is_read)?;
                    if (is_read && a) || (!is_read && b) {
                        ready |= bit as u128;
                    }
                }
                if let Some(c) = cache && n != 0 {
                    c.table_ptr = tptr;
                    c.generation = tgen;
                    c.r_bits = req_r;
                    c.w_bits = req_w;
                    c.fixed = fixed as u64;
                    c.count = n as u8;
                    c.entries[..n].copy_from_slice(&entries[..n]);
                }
            }
            Some(ready)
        })
    }??;
    if ready == 0 && !zero_timeout {
        return None;
    }
    crate::mm::write_resident_words(ptr as _, &ready.to_ne_bytes()[..bytes], guard)
        .then_some(Ok(ready.count_ones() as isize))
}

/// Nonblocking socket read/write/sendto/recvfrom completion for fast_syscall_dispatch.
/// Returns `Some(res)` only when the operation completed without parking or yielding.
/// Borrows the descriptor directly under UP IRQ-off exclusion without cloning `Arc<Socket>`.
#[inline(never)]
pub(crate) fn try_socket_nonblock_irq_off(
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
) -> Option<axerrno::AxResult<isize>> {
    let nr = uctx.sysno();
    let len = uctx.arg2();
    let page = memory_addr::PAGE_SIZE_4K;
    if nr == Sysno::sendto as usize || nr == Sysno::recvfrom as usize {
        if !(1..page).contains(&len) {
            return None;
        }
        return unsafe {
            local_descriptor(uctx.arg0() as i32, |fd| {
                let DescriptorFile::Other(file) = fd else { return None };
                let sock = file.downcast_ref::<crate::file::Socket>()?;
                match resident_socket_io(sock, uctx, guard, None)? {
                    FastCall::Done(res) => Some(res),
                    _ => None,
                }
            })
        }?;
    }
    let buf = uctx.arg1() as *mut u8;
    if !((1..page).contains(&len)
        || (5 * page..16 * page).contains(&len)
        || ((4 * page..=33 * page).contains(&len) && (len | buf.addr()).is_multiple_of(page)))
    {
        return None;
    }
    unsafe {
        local_descriptor(uctx.arg0() as i32, |fd| {
            let DescriptorFile::Other(file) = fd else { return None };
            let sock = file.downcast_ref::<crate::file::Socket>()?;
            if len >= page {
                let write = nr == Sysno::write as usize;
                if (len | buf.addr()).is_multiple_of(page)
                    && crate::mm::check_access(buf.addr(), len).is_ok()
                    && let Some(result) = sock.0.try_staged_io(buf.addr(), len, write)
                {
                    return Some(result.map(|n| n as isize));
                }
                let head = page - (buf.addr() & (page - 1));
                let user = crate::mm::ResidentBuffer::new(buf, head, guard)?;
                sock.0.try_udp_pages(buf.addr(), len, write, |chunk| {
                    if write { user.load(chunk) } else { user.store(chunk) }
                })?;
                return Some(Ok(len as isize));
            }
            match resident_socket_io(sock, uctx, guard, None)? {
                FastCall::Done(res) => Some(res),
                _ => None,
            }
        })
    }?
}

/// Nonblocking clock_gettime and futex fast completions for fast_syscall_dispatch.
#[inline(always)]
pub(crate) fn try_clock_gettime_irq_off(
    clk_id: u32,
    ts_ptr: usize,
    guard: &NoPreemptIrqSave,
) -> Option<axerrno::AxResult<isize>> {
    let now = super::time::system_clock(clk_id)?;
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&now.as_secs().to_ne_bytes());
    bytes[8..].copy_from_slice(&u64::from(now.subsec_nanos()).to_ne_bytes());
    write_resident_guarded(ts_ptr as _, &bytes, guard).then_some(Ok(0))
}

/// Syscalls with one synchronous result, no wait registration and no
/// scheduled signal delivery. A miss goes directly to the generic syscall.
#[inline(always)]
pub(crate) fn try_complete_irq_off(
    uctx: &mut UserContext,
    thr: &crate::task::Thread,
    guard: &NoPreemptIrqSave,
) -> Option<axerrno::AxResult<isize>> {
    let nr = uctx.sysno();
    Some(match nr {
        n if n == Sysno::rt_sigreturn as usize => {
            // SAFETY: the fixup reports success only after every byte is copied.
            unsafe {
                thr.signal.restore_irq_off(uctx, |src, dst| {
                    crate::mm::read_resident_uninit(src, dst, guard)
                })?;
            }
            Ok(uctx.retval() as isize)
        }
        n if n == Sysno::kill as usize => {
            let pid = uctx.arg0() as i32;
            if pid <= 0 || pid as u32 != thr.proc_data.proc.pid() {
                return None;
            }
            let sig = starry_signal::Signo::from_repr(u8::try_from(uctx.arg1() as u32).ok()?)?;
            // The compact handler rejects pending, masked and special signals.
            // On a miss the ordinary send path remains responsible for queueing.
            thr.signal.try_deliver_user_irq_off(uctx, sig, |dst, src| {
                crate::mm::write_resident_words(dst, src, guard)
            })?;
            Ok(uctx.retval() as isize)
        }
        n if n == Sysno::write as usize || n == Sysno::pwrite64 as usize => {
            let ptr = uctx.arg1() as *const u8;
            let len = uctx.arg2();
            let write = |file: &File| resident_file_io(file, uctx, guard);
            // A pending zero run may span pages. Only advance the cursor
            // when the entire nonfaulting scan succeeds.
            let pending = |room: usize| {
                if nr != Sysno::write as usize || len > room || len < 512
                    || axtask::future::has_realtime_timer()
                {
                    return None;
                }
                crate::mm::VmBytes::new(ptr, len).take_resident_zeroes(guard)
            };
            // SAFETY: only bounded copies with exception fixups under the
            // UP guard. A miss leaves the original arguments intact.
            let n = unsafe { local_descriptor(uctx.arg0() as i32, |fd| match fd {
                DescriptorFile::Ephemeral(handle) => handle.try_write_irq_off(write, pending),
                _ => write(fd.as_file()?),
            }) }??;
            Ok(n as isize)
        }
        n if n == Sysno::read as usize
            || n == Sysno::lseek as usize
            || n == Sysno::pread64 as usize =>
        {
            // SAFETY: same bounded descriptor borrow as for writes.
            let n = unsafe { local_descriptor(uctx.arg0() as i32, |fd| {
                resident_file_io(fd.as_file()?, uctx, guard)
            }) }??;
            Ok(n as isize)
        }
        n if n == Sysno::readv as usize || n == Sysno::writev as usize => {
            Ok(resident_vector_io(uctx, guard)?)
        }
        n if n == Sysno::pselect6 as usize => try_pselect6_irq_off(uctx, guard)?,
        n if n == Sysno::brk as usize
            || n == Sysno::mmap as usize
            || n == Sysno::munmap as usize
            || n == Sysno::mprotect as usize
            || n == Sysno::madvise as usize =>
        {
            super::mm::try_anon_syscall(uctx, &thr.proc_data, guard)?
        }
        _ => return None,
    })
}
