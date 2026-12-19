use alloc::sync::Arc;
use core::{task::Context, time::Duration};

use axerrno::{AxError, AxResult, LinuxError};
use axhal::uspace::UserContext;
use axio::Read;
use axpoll::{IoEvents, Pollable};
use axtask::future::{self, block_on, blocking_io, poll_io};
use bitmaps::{Bitmap, Bits, BitsImpl};
use linux_raw_sys::general::*;
use smallvec::SmallVec;
use starry_signal::SignalSet;
use starry_vm::{VmPtr, vm_write_slice};

use crate::{
    file::{FileLike, current_files},
    mm::{UserConstPtr, UserPtr, VmBytes, nullable},
    syscall::signal::check_sigset_size,
    task::{AsThread, check_signals},
    time::TimeValueLike,
};

struct SelectFile {
    file: Arc<dyn FileLike>,
    index: usize,
    interest: IoEvents,
}

#[derive(Default)]
struct SelectFiles(SmallVec<[SelectFile; 8]>);

impl Pollable for SelectFiles {
    fn poll(&self) -> IoEvents {
        unreachable!()
    }

    fn register(&self, cx: &mut Context<'_>, _: IoEvents) {
        let mut network_registered = 0u64;
        for entry in &self.0 {
            entry.file.register_in_batch(
                cx,
                entry.interest | IoEvents::ALWAYS_POLL,
                &mut network_registered,
            );
        }
    }
}

fn select_bits<const N: usize>(
    nfds: usize,
    pointers: [UserPtr<__kernel_fd_set>; 3],
    timeout: Option<Duration>,
) -> AxResult<isize>
where
    BitsImpl<N>: Bits,
{
    let bytes = nfds.div_ceil(usize::BITS as usize) * size_of::<usize>();
    let mut input = [Bitmap::<N>::new(); 3];
    for (ptr, bits) in pointers.iter().zip(&mut input) {
        if bytes != 0 && !ptr.is_null() {
            VmBytes::new(ptr.address().as_ptr(), bytes).read(&mut bits.as_mut()[..bytes])?;
            *bits &= Bitmap::mask(nfds);
        }
    }
    let [read, write, except] = &input;
    let mut files = SelectFiles::default();
    let mut ready = [Bitmap::<N>::new(); 3];
    let (fixed_count, immediate_count) = {
        let handle = current_files();
        let table = handle.read();
        let mut fixed = Bitmap::<N>::new();
        let dest = fixed.as_mut();
        dest.copy_from_slice(&table.always_ready().as_bytes()[..dest.len()]);
        ready[0] = *read & fixed;
        ready[1] = *write & fixed;
        let fixed_count = ready[0].len() + ready[1].len();
        let dynamic = (*read | *write | *except) & !fixed;
        // Fast path: probe dynamic fds directly under the table read guard
        // without cloning Arc<dyn FileLike> or calling wall_time().
        let mut count = fixed_count;
        for index in &dynamic {
            let file = table.get(index).ok_or(AxError::BadFileDescriptor)?;
            let raw = file.inner.readiness();
            if read.get(index) && raw.intersects(IoEvents::IN | IoEvents::HUP | IoEvents::ERR) {
                ready[0].set(index, true);
                count += 1;
            }
            if write.get(index) && raw.intersects(IoEvents::OUT | IoEvents::ERR) {
                ready[1].set(index, true);
                count += 1;
            }
            if except.get(index) && raw.intersects(IoEvents::PRI | IoEvents::ERR) {
                ready[2].set(index, true);
                count += 1;
            }
        }
        if count == 0 && !dynamic.is_empty() {
            for index in &dynamic {
                let file = table.get(index).ok_or(AxError::BadFileDescriptor)?;
                let mut interest = IoEvents::empty();
                interest.set(IoEvents::IN, read.get(index));
                interest.set(IoEvents::OUT, write.get(index));
                interest.set(IoEvents::ERR, except.get(index));
                files.0.push(SelectFile {
                    file: file.inner.pin().into_file(),
                    index,
                    interest,
                });
            }
        }
        (fixed_count, count)
    };
    axtask::future::poll_rt_preempt();
    let count = if immediate_count != 0 {
        immediate_count
    } else {
        let mut scan_ready = |allow_poll: bool| {
            let mut count = fixed_count;
            for entry in &files.0 {
                axtask::future::poll_rt_preempt();
                let raw = entry.file.readiness();
                if entry.interest.contains(IoEvents::IN)
                    && raw.intersects(IoEvents::IN | IoEvents::HUP | IoEvents::ERR)
                {
                    ready[0].set(entry.index, true);
                    count += 1;
                }
                if entry.interest.contains(IoEvents::OUT)
                    && raw.intersects(IoEvents::OUT | IoEvents::ERR)
                {
                    ready[1].set(entry.index, true);
                    count += 1;
                }
                if entry.interest.contains(IoEvents::ERR)
                    && raw.intersects(IoEvents::PRI | IoEvents::ERR)
                {
                    ready[2].set(entry.index, true);
                    count += 1;
                }
            }
            if count != 0 {
                return Ok(count);
            }
            if allow_poll && !files.0.is_empty() {
                let mut network_polled = false;
                for entry in &files.0 {
                    axtask::future::poll_rt_preempt();
                    let raw = entry.file.poll_in_batch(&mut network_polled);
                    if entry.interest.contains(IoEvents::IN)
                        && raw.intersects(IoEvents::IN | IoEvents::HUP | IoEvents::ERR)
                    {
                        ready[0].set(entry.index, true);
                        count += 1;
                    }
                    if entry.interest.contains(IoEvents::OUT)
                        && raw.intersects(IoEvents::OUT | IoEvents::ERR)
                    {
                        ready[1].set(entry.index, true);
                        count += 1;
                    }
                    if entry.interest.contains(IoEvents::ERR)
                        && raw.intersects(IoEvents::PRI | IoEvents::ERR)
                    {
                        ready[2].set(entry.index, true);
                        count += 1;
                    }
                }
                if count != 0 {
                    return Ok(count);
                }
            }
            // An unsuccessful scan leaves all three output masks empty.
            Err(AxError::WouldBlock)
        };
        match blocking_io(&files, IoEvents::empty(), true, || scan_ready(true)) {
            Err(AxError::WouldBlock) if timeout == Some(Duration::ZERO) => Ok(0),
            Err(AxError::WouldBlock) => {
                // Only read the hardware clock when we actually need to sleep.
                let deadline = timeout
                    .filter(|d| !d.is_zero())
                    .and_then(|d| d.checked_add(axhal::time::wall_time()));
                // The synchronous scan just found nothing. Register the waker
                // before the next scan; that recheck catches racing arrivals.
                let mut phase = 0u8;
                block_on(future::timeout_at(
                    deadline,
                    poll_io(&files, IoEvents::empty(), false, || match phase {
                        0 => {
                            phase = 1;
                            Err(AxError::WouldBlock)
                        }
                        1 => {
                            phase = 2;
                            scan_ready(false)
                        }
                        _ => scan_ready(true),
                    }),
                ))
                .unwrap_or(Ok(0))
            }
            result => result,
        }?
    };
    for (ptr, bits) in pointers.iter().zip(&ready) {
        if bytes != 0 && !ptr.is_null() {
            vm_write_slice(ptr.address().as_mut_ptr(), &bits.as_bytes()[..bytes])?;
        }
    }
    Ok(count as isize)
}

fn do_select(
    nfds: u32,
    readfds: UserPtr<__kernel_fd_set>,
    writefds: UserPtr<__kernel_fd_set>,
    exceptfds: UserPtr<__kernel_fd_set>,
    timeout: Option<Duration>,
) -> AxResult<isize> {
    if nfds > __FD_SETSIZE {
        return Err(AxError::InvalidInput);
    }
    let pointers = [readfds, writefds, exceptfds];
    if nfds <= 64 {
        select_bits::<64>(nfds as usize, pointers, timeout)
    } else {
        select_bits::<{ __FD_SETSIZE as usize }>(nfds as usize, pointers, timeout)
    }
}

#[cfg(target_arch = "x86_64")]
pub fn sys_select(
    nfds: u32,
    readfds: UserPtr<__kernel_fd_set>,
    writefds: UserPtr<__kernel_fd_set>,
    exceptfds: UserPtr<__kernel_fd_set>,
    timeout: UserConstPtr<timeval>,
) -> AxResult<isize> {
    do_select(
        nfds,
        readfds,
        writefds,
        exceptfds,
        if timeout.is_null() {
            None
        } else {
            // The ABI structure consists solely of integer fields.
            let time = unsafe {
                timeout
                    .address()
                    .as_ptr_of::<timeval>()
                    .vm_read_uninit()?
                    .assume_init()
            };
            Some(time.try_into_time_value()?)
        },
    )
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SignalSetWithSize {
    set: UserConstPtr<SignalSet>,
    sigsetsize: usize,
}

pub fn sys_pselect6(
    uctx: &mut UserContext,
    nfds: u32,
    readfds: UserPtr<__kernel_fd_set>,
    writefds: UserPtr<__kernel_fd_set>,
    exceptfds: UserPtr<__kernel_fd_set>,
    timeout: UserConstPtr<timespec>,
    sigmask: UserConstPtr<SignalSetWithSize>,
) -> AxResult<isize> {
    let timeout = if timeout.is_null() {
        None
    } else {
        // The ABI structure consists solely of integer fields.
        let time = unsafe {
            timeout
                .address()
                .as_ptr_of::<timespec>()
                .vm_read_uninit()?
                .assume_init()
        };
        Some(time.try_into_time_value()?)
    };
    if nfds > __FD_SETSIZE {
        return Err(AxError::InvalidInput);
    }
    let select = || do_select(nfds, readfds, writefds, exceptfds, timeout);
    let Some(arg) = nullable!(sigmask.get_as_ref())? else {
        return select();
    };
    check_sigset_size(arg.sigsetsize)?;
    let set = arg.set;
    let Some(mask) = nullable!(set.get_as_ref())?.copied() else {
        return select();
    };

    let curr = axtask::current();
    let thr = curr.as_thread();
    let previous = thr.signal.set_blocked(mask);
    // A signal queued while blocked may already be deliverable with this mask.
    // Save the caller's EINTR and original mask in the signal frame, exactly
    // as sigsuspend does. The live context then holds the handler's argument.
    uctx.set_retval(-LinuxError::EINTR.code() as usize);
    if check_signals(thr, uctx, Some(previous)) {
        return Ok(uctx.retval() as isize);
    }
    let result = select();
    if matches!(result, Err(AxError::Interrupted)) && check_signals(thr, uctx, Some(previous)) {
        return Ok(uctx.retval() as isize);
    }
    thr.signal.set_blocked(previous);
    result
}
