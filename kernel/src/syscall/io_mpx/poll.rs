use axerrno::{AxError, AxResult};
use axhal::{time::TimeValue, uspace::UserContext};
use axpoll::IoEvents;
use axtask::future::{self, block_on, poll_io};
use linux_raw_sys::general::{POLLNVAL, pollfd, timespec};
use starry_signal::SignalSet;

use super::{FdPollSet, PollFile};
use crate::{
    file::{DescriptorFile, current_files},
    mm::{UserConstPtr, UserPtr, nullable},
    syscall::signal::check_sigset_size,
    task::with_blocked_signals,
    time::TimeValueLike,
};

fn matched(mut ready: IoEvents, events: IoEvents) -> i16 {
    if ready.contains(IoEvents::IN) {
        ready |= IoEvents::RDNORM;
    }
    if ready.contains(IoEvents::OUT) {
        ready |= IoEvents::WRNORM;
    }
    (ready & events).bits() as i16
}

fn do_poll(poll_fds: &mut [pollfd], timeout: Option<TimeValue>) -> AxResult<isize> {
    debug!("do_poll fds={poll_fds:?} timeout={timeout:?}");

    let mut fds = FdPollSet::default();
    let mut ready = 0;
    {
        let handle = current_files();
        let table = handle.read();
        // Probe borrowed descriptors first. A ready result needs neither
        // cloned files nor a timer, even for a mix of valid and invalid fds.
        for fd in &mut *poll_fds {
            fd.revents = if fd.fd < 0 {
                0
            } else if let Some(entry) = table.get(fd.fd as usize) {
                let events = IoEvents::from_bits_truncate(fd.events as u32) | IoEvents::ALWAYS_POLL;
                matched(entry.inner.readiness(), events)
            } else {
                POLLNVAL as _
            };
            ready += isize::from(fd.revents != 0);
        }
        if ready == 0 {
            // Pin the same open files before releasing the table. An
            // ephemeral file is always IN | OUT, so it cannot become ready
            // for any remaining interest and need not be promoted here.
            for (index, fd) in poll_fds.iter().enumerate() {
                let Some(entry) = table.get(fd.fd as usize) else {
                    continue;
                };
                if matches!(entry.inner, DescriptorFile::Ephemeral(_)) {
                    continue;
                }
                fds.0.push(PollFile {
                    file: entry.inner.pin().into_file(),
                    events: IoEvents::from_bits_truncate(fd.events as u32) | IoEvents::ALWAYS_POLL,
                    index,
                });
            }
        }
    }
    future::poll_rt_preempt();
    if ready != 0 {
        return Ok(ready);
    }

    let mut scan = || {
        let mut network_polled = false;
        let mut count = 0;
        for entry in &fds.0 {
            future::poll_rt_preempt();
            let raw = entry.file.poll_in_batch(&mut network_polled);
            let revents = matched(raw, entry.events);
            poll_fds[entry.index].revents = revents;
            count += isize::from(revents != 0);
        }
        if count != 0 {
            Ok(count)
        } else {
            Err(AxError::WouldBlock)
        }
    };
    if timeout == Some(TimeValue::ZERO) {
        return match scan() {
            Err(AxError::WouldBlock) => Ok(0),
            result => result,
        };
    }
    // poll_io rechecks after installing the wakers to close the race.
    block_on(future::timeout(
        timeout,
        poll_io(&fds, IoEvents::empty(), false, scan),
    ))
    .unwrap_or(Ok(0))
}

#[cfg(target_arch = "x86_64")]
pub fn sys_poll(fds: UserPtr<pollfd>, nfds: u32, timeout: i32) -> AxResult<isize> {
    let fds = if nfds == 0 { &mut [] } else { fds.get_as_mut_slice(nfds as usize)? };
    let timeout = if timeout < 0 {
        None
    } else {
        Some(TimeValue::from_millis(timeout as u64))
    };
    do_poll(fds, timeout)
}

pub fn sys_ppoll(
    uctx: &mut UserContext,
    fds: UserPtr<pollfd>,
    nfds: i32,
    timeout: UserConstPtr<timespec>,
    sigmask: UserConstPtr<SignalSet>,
    sigsetsize: usize,
) -> AxResult<isize> {
    check_sigset_size(sigsetsize)?;
    // nfds == 0 is a signal-aware sleep. No user array is required.
    let fds = if nfds == 0 {
        &mut []
    } else {
        fds.get_as_mut_slice(nfds.try_into().map_err(|_| AxError::InvalidInput)?)?
    };
    let timeout = nullable!(timeout.get_as_ref())?
        .map(|ts| ts.try_into_time_value())
        .transpose()?;
    let mask = nullable!(sigmask.get_as_ref())?.copied();
    with_blocked_signals(uctx, mask, || do_poll(fds, timeout))
}
