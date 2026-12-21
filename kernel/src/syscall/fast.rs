//! Nonblocking syscall completions in the single-CPU user-return loop.
//! A miss gives the ordinary handler the original, unmodified arguments.
use axerrno::AxError;
use axhal::uspace::UserContext;
use axio::SeekFrom;
use kernel_guard::NoPreemptIrqSave;
use linux_raw_sys::general::{FUTEX_WAIT_PRIVATE, FUTEX_WAKE_PRIVATE};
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
}

/// Only bounded, nonblocking operations are permitted here. None means
/// retry with IRQs enabled and no outstanding descriptor or waiter.
#[inline(never)]
pub(crate) fn try_irq_off(
    uctx: &mut UserContext, thr: &crate::task::Thread, guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<FastCall> {
    let nr = uctx.sysno();
    if nr == Sysno::sendto as usize || nr == Sysno::recvfrom as usize {
        if !(1..=64).contains(&uctx.arg2()) {
            return None;
        }
        // SAFETY: pin the socket before touching any queue. The descriptor
        // borrow ends before a receiver can be made runnable.
        let file = unsafe {
            local_descriptor(uctx.arg0() as i32, |fd| match fd {
                DescriptorFile::Other(file) => Some(file.clone()),
                _ => None,
            })
        }??;
        return socket_io(&file.downcast_arc().ok()?, uctx, guard, true);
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
            if let DescriptorFile::Other(file) = file {
                if let Some(regular) = file.downcast_ref::<File>() {
                    return scalar_io(regular, nr == Sysno::write as usize, buf, len, guard);
                }
                if (1..=64).contains(&len) && file.is::<crate::file::Socket>() {
                    socket = Some(file.clone());
                }
                return None;
            }
            if let DescriptorFile::Ephemeral(handle) = file {
                // Never pin or promote a file inside the local borrow. All
                // loads have exception fixups, and a failed commit is inert.
                if nr != Sysno::write as usize || !(512..=16 * 1024).contains(&len)
                    || axtask::future::has_realtime_timer()
                {
                    return None;
                }
                let n = crate::mm::VmBytes::new(buf, len).take_resident_zeroes(guard)?;
                let n = handle.try_write_zero_irq_off(n)?;
                return Some(FastCall::Done(Ok(n as isize)));
            }
            let DescriptorFile::Pipe(pipe) = file else { return None };
            if !(1..=8).contains(&len) { return None; }
            if nr == Sysno::write as usize {
                reader = pipe.write_irq_off(buf, len, guard)?;
                return Some(FastCall::Done(Ok(len as isize)));
            }
            match pipe.read_irq_off(buf, len, guard) {
                Ok(LocalRead::Wait(pin)) => Some(FastCall::Wait(super::ReadEndpoint::Pipe(pin))),
                Ok(LocalRead::Copied(n)) => Some(FastCall::Done(Ok(n as isize))),
                Err(e) => Some(FastCall::Done(Err(e))),
                _ => None,
            }
        }) }?;
        if let Some(socket) = socket {
            return socket_io(&socket.downcast_arc().ok()?, uctx, guard, true);
        }
        if let Some(task) = reader { axtask::handoff_pipe_reader(task, guard); }
        return action;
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
            FUTEX_WAIT_PRIVATE if uctx.arg3() == 0 => {
                let mut bytes = [0u8; 4];
                if !read_resident_guarded(addr as _, &mut bytes, guard)
                    || u32::from_ne_bytes(bytes) == uctx.arg2() as u32
                {
                    return None;
                }
                Err(AxError::WouldBlock)
            }
            FUTEX_WAKE_PRIVATE if thr.proc_data.memory.read().futex_table.empty_irq_off(addr, guard) => Ok(0),
            _ => return None,
        }
    } else if nr == Sysno::lseek as usize || nr == Sysno::readv as usize || nr == Sysno::writev as usize {
        // SAFETY: only try-locks and bounded resident copies are allowed.
        let n = unsafe { local_descriptor(uctx.arg0() as i32, |fd| {
            let DescriptorFile::Other(file) = fd else { return None };
            let file = file.downcast_ref::<File>()?;
            if nr == Sysno::lseek as usize {
                let pos = match uctx.arg2() as i32 {
                    0 => SeekFrom::Start(uctx.arg1() as _),
                    1 => SeekFrom::Current(uctx.arg1() as _),
                    2 => SeekFrom::End(uctx.arg1() as _),
                    _ => return None,
                };
                return if file.direct_memory() {
                    file.inner().try_memory_seek(pos).map(|p| p as isize)
                } else {
                    file.inner().try_cached_seek(pos).map(|p| p as isize)
                };
            }
            vector_io(file, nr == Sysno::writev as usize, uctx.arg1(), uctx.arg2(), guard)
        }) }??;
        Ok(n)
    } else if nr == Sysno::pread64 as usize || nr == Sysno::pwrite64 as usize {
        let offset = uctx.arg3() as i64;
        if offset < 0 { return None; }
        let buf = uctx.arg1() as *mut u8;
        let len = uctx.arg2();
        let write = nr == Sysno::pwrite64 as usize;
        // SAFETY: only try-locks and bounded resident copies are allowed.
        let n = unsafe { local_descriptor(uctx.arg0() as i32, |fd| {
            let DescriptorFile::Other(file) = fd else { return None };
            let file = file.downcast_ref::<File>()?;
            let copy = |off: usize, bytes: &mut [u8]| {
                let ptr = buf.wrapping_add(off);
                if write { read_resident_guarded(ptr, bytes, guard) }
                else { write_resident_guarded(ptr, bytes, guard) }
            };
            if file.direct_memory() {
                file.inner().try_resident_memory_io_at(write, len, offset as u64, copy)
            } else {
                file.inner().try_resident_cached_io(write, len, Some(offset as u64), copy)
            }
        }) }??;
        Ok(n as isize)
    } else {
        return None;
    }))
}

// Called after the fd borrow ends. The IP layer only tries queue locks and
// receives commit only after copying the payload and optional source address.
pub(super) fn socket_io(
    pin: &alloc::sync::Arc<crate::file::Socket>,
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
    may_park: bool,
) -> Option<FastCall> {
    use core::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use linux_raw_sys::net::{AF_INET, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK, MSG_TRUNC};

    let socket = &pin.0;
    let nr = uctx.sysno();
    let ptr = uctx.arg1() as *mut u8;
    let len = uctx.arg2();
    let addressed = nr == Sysno::sendto as usize || nr == Sysno::recvfrom as usize;
    let flags = if addressed { uctx.arg3() as u32 } else { 0 };
    let addr = if addressed { uctx.arg4() } else { 0 };
    let nonblock = flags & MSG_DONTWAIT != 0;
    let result = if nr == Sysno::sendto as usize || nr == Sysno::write as usize {
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL) != 0 {
            return None;
        }
        let dest = if addr != 0 && uctx.arg5() != 0 {
            let mut raw = [0; 16];
            if uctx.arg5() != raw.len()
                || !read_resident_guarded(addr as _, &mut raw, guard)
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
        let mut payload = [0; 64];
        if !read_resident_guarded(ptr, &mut payload[..len], guard) {
            return None;
        }
        socket.try_send_loopback(&payload[..len], dest, nonblock)?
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
            if !read_resident_guarded(addrlen as _, &mut cap, guard)
                || u32::from_ne_bytes(cap) < 16
                || overlaps(addrlen, 4, addr, 16)
                || overlaps(addrlen, 4, ptr as usize, len)
                || overlaps(addr, 16, ptr as usize, len)
            {
                return None;
            }
        }
        let result = socket.try_recv_loopback(len, opts, |data, peer| {
            let SocketAddr::V4(peer) = peer else { return false };
            if !data.is_empty() && !write_resident_guarded(ptr, data, guard) {
                return false;
            }
            if addr == 0 {
                return true;
            }
            let mut raw = [0; 16];
            raw[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
            raw[2..4].copy_from_slice(&peer.port().to_be_bytes());
            raw[4..8].copy_from_slice(&peer.ip().octets());
            write_resident_guarded(addr as _, &raw, guard)
                && write_resident_guarded(addrlen as _, &16u32.to_ne_bytes(), guard)
        });
        if let Some(result) = result {
            result
        } else {
            // SAFETY: only the initial UP user loop passes may_park. It
            // transfers this guard and the pinned endpoint into UserWait.
            if !may_park || nonblock || !unsafe { socket.reserve_loopback_read(len) } {
                return None;
            }
            return Some(FastCall::Wait(super::ReadEndpoint::Socket(pin.clone())));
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

// musl and other stdio implementations flush a short vector. Copy the
// vector once, validate all lengths, and advance the shared cursor once.
fn vector_io(
    file: &File, write: bool, addr: usize, count: usize, guard: &NoPreemptIrqSave,
) -> Option<isize> {
    if !(1..=2).contains(&count) { return None; }
    let mut raw = [0u8; 32];
    let bytes = &mut raw[..count * 16];
    if !read_resident_guarded(addr as _, bytes, guard) { return None; }
    let mut vectors = [(0usize, 0usize); 2];
    let mut len = 0usize;
    for (slot, v) in vectors.iter_mut().zip(bytes.chunks_exact(16)) {
        slot.0 = usize::from_ne_bytes(v[..8].try_into().ok()?);
        slot.1 = usize::from_ne_bytes(v[8..].try_into().ok()?);
        len = len.checked_add(slot.1)?;
    }
    let copy = |mut off: usize, mut chunk: &mut [u8]| {
        for &(base, size) in &vectors[..count] {
            if off >= size { off -= size; continue; }
            let ptr = base.wrapping_add(off) as *mut u8;
            let n = chunk.len().min(size - off);
            let ok = if write { read_resident_guarded(ptr, &mut chunk[..n], guard) }
                else { write_resident_guarded(ptr, &chunk[..n], guard) };
            if !ok { return false; }
            chunk = &mut chunk[n..];
            if chunk.is_empty() { break; }
            off = 0;
        }
        chunk.is_empty()
    };
    let n = if file.direct_memory() {
        let n = file.inner().try_resident_memory_io(write, len, copy)?;
        crate::profile::memory_io();
        n
    } else {
        file.inner().try_resident_cached_io(write, len, None, copy)?
    };
    Some(n as isize)
}

// Only one resident read/write set. Dynamic descriptors may poll devices
// or take sleeping locks, so leave the entire operation to select_bits.
// A single page and one output avoid replay after a partial copyout.
fn try_pselect6_irq_off(
    uctx: &UserContext,
    guard: &NoPreemptIrqSave,
) -> Option<axerrno::AxResult<isize>> {
    let nfds = uctx.arg0();
    if !(1..=128).contains(&nfds) || uctx.arg3() != 0 {
        return None;
    }
    let ptr = match (uctx.arg1(), uctx.arg2()) {
        (0, p) | (p, 0) if p != 0 => p,
        _ => return None,
    };
    let bytes = nfds.div_ceil(64) * 8;
    if (ptr & 4095) + bytes > 4096 {
        return None;
    }
    if uctx.arg4() != 0 {
        let mut timeout = [0u8; 16];
        if !crate::mm::read_resident_words(uctx.arg4() as _, &mut timeout, guard)
            || i64::from_ne_bytes(timeout[..8].try_into().unwrap()) < 0
            || u64::from_ne_bytes(timeout[8..].try_into().unwrap()) >= 1_000_000_000
        {
            return None;
        }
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
    let mut set = [0u8; 16];
    if !crate::mm::read_resident_words(ptr as _, &mut set[..bytes], guard) {
        return None;
    }
    let bits = u128::from_ne_bytes(set) & (u128::MAX >> (128 - nfds));
    if bits == 0 { return None; }
    // SAFETY: UP with interrupts disabled. Only borrow the existing
    // bitmap, without invoking a file or touching user memory.
    let fixed = unsafe {
        crate::file::with_local_files(|table| {
            u128::from_ne_bytes(table.always_ready().as_bytes()[..16].try_into().unwrap())
        })
    }?;
    if bits & !fixed != 0 { return None; }
    crate::mm::write_resident_words(ptr as _, &bits.to_ne_bytes()[..bytes], guard)
        .then_some(Ok(bits.count_ones() as isize))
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
    Some(if nr == Sysno::fstat as usize || nr == Sysno::statx as usize
        || nr == linux_raw_sys::general::__NR_newfstatat as usize
    {
        super::fs::try_fstat_irq_off(uctx, guard)?
    } else if nr == Sysno::unlinkat as usize {
        if uctx.arg0() as i32 != linux_raw_sys::general::AT_FDCWD || uctx.arg2() != 0 {
            return None;
        }
        crate::mm::with_resident_path_words(uctx.arg1() as _, guard, |path, sep| {
            axfs::FS_CONTEXT.try_unlink_sibling_irq_off(path, sep)
        })?
        .map(|_| 0)
    } else if nr == Sysno::rt_sigreturn as usize {
        // SAFETY: the fixup reports success only after every byte is copied.
        unsafe {
            thr.signal.restore_irq_off(uctx, |src, dst| {
                crate::mm::read_resident_uninit(src, dst, guard)
            })?;
        }
        Ok(uctx.retval() as isize)
    } else if nr == Sysno::kill as usize {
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
    } else if nr == Sysno::rt_sigaction as usize {
        super::signal::try_rt_sigaction_irq_off(uctx, thr, guard)?
    } else if nr == Sysno::close as usize {
        unsafe { crate::file::try_close_ephemeral_irq_off(uctx.arg0() as i32) }?
    } else if nr == Sysno::brk as usize || nr == Sysno::mmap as usize
        || nr == Sysno::munmap as usize || nr == Sysno::mprotect as usize || nr == Sysno::madvise as usize
    {
        super::mm::try_anon_syscall(uctx, &thr.proc_data, guard)?
    } else if nr == Sysno::pselect6 as usize {
        try_pselect6_irq_off(uctx, guard)?
    } else {
        return None;
    })
}
