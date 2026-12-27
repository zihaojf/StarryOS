use axerrno::{AxError, AxResult};
use axhal::time::{TimeValue, monotonic_time, monotonic_time_nanos, nanos_to_ticks, wall_time};
use axtask::current;
use linux_raw_sys::general::{
    __kernel_clockid_t, CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE,
    CLOCK_MONOTONIC_RAW, CLOCK_PROCESS_CPUTIME_ID, CLOCK_REALTIME, CLOCK_REALTIME_COARSE,
    CLOCK_THREAD_CPUTIME_ID, itimerval, timespec, timeval,
};
use starry_vm::{VmMutPtr, VmPtr};

use crate::{
    task::{AsThread, ITimerType},
    time::TimeValueLike,
};

pub(super) fn system_clock(clock: u32) -> Option<TimeValue> {
    Some(match clock {
        CLOCK_REALTIME
        | CLOCK_REALTIME_COARSE
        | linux_raw_sys::general::CLOCK_REALTIME_ALARM
        | linux_raw_sys::general::CLOCK_TAI => wall_time(),
        CLOCK_MONOTONIC
        | CLOCK_MONOTONIC_RAW
        | CLOCK_MONOTONIC_COARSE
        | CLOCK_BOOTTIME
        | linux_raw_sys::general::CLOCK_BOOTTIME_ALARM => monotonic_time(),
        _ => return None,
    })
}

pub fn sys_clock_gettime(clock_id: __kernel_clockid_t, ts: *mut timespec) -> AxResult<isize> {
    let now = match clock_id as u32 {
        CLOCK_PROCESS_CPUTIME_ID | CLOCK_THREAD_CPUTIME_ID => {
            let (utime, stime) = crate::task::thread_cpu_time(current().as_thread());
            utime + stime
        }
        clock => system_clock(clock).ok_or(AxError::InvalidInput)?,
    };
    ts.vm_write(timespec::from_time_value(now))?;
    Ok(0)
}

pub fn sys_gettimeofday(
    ts: *mut timeval,
    tz: *mut linux_raw_sys::general::timezone,
) -> AxResult<isize> {
    if let Some(ts) = ts.nullable() {
        ts.vm_write(timeval::from_time_value(wall_time()))?;
    }
    if let Some(tz) = tz.nullable() {
        tz.vm_write(linux_raw_sys::general::timezone {
            tz_minuteswest: 0,
            tz_dsttime: 0,
        })?;
    }
    Ok(0)
}

pub fn sys_clock_getres(clock_id: __kernel_clockid_t, res: *mut timespec) -> AxResult<isize> {
    use linux_raw_sys::general::{CLOCK_BOOTTIME_ALARM, CLOCK_REALTIME_ALARM, CLOCK_TAI};
    match clock_id as u32 {
        CLOCK_REALTIME
        | CLOCK_REALTIME_COARSE
        | CLOCK_MONOTONIC
        | CLOCK_MONOTONIC_COARSE
        | CLOCK_MONOTONIC_RAW
        | CLOCK_BOOTTIME
        | CLOCK_PROCESS_CPUTIME_ID
        | CLOCK_THREAD_CPUTIME_ID
        | CLOCK_REALTIME_ALARM
        | CLOCK_BOOTTIME_ALARM
        | CLOCK_TAI => {}
        _ => return Err(AxError::InvalidInput),
    }
    if let Some(res) = res.nullable() {
        // Report the timer API resolution independently of the counter tick.
        let resolution = match clock_id as u32 {
            CLOCK_REALTIME_COARSE | CLOCK_MONOTONIC_COARSE => TimeValue::from_millis(1),
            _ => TimeValue::from_nanos(1),
        };
        res.vm_write(timespec::from_time_value(resolution))?;
    }
    Ok(0)
}

#[repr(C)]
pub struct Tms {
    /// user time
    tms_utime: usize,
    /// system time
    tms_stime: usize,
    /// user time of children
    tms_cutime: usize,
    /// system time of children
    tms_cstime: usize,
}

pub fn sys_times(tms: *mut Tms) -> AxResult<isize> {
    let (utime, stime) = crate::task::thread_cpu_time(current().as_thread());
    let utime = utime.as_micros() as usize;
    let stime = stime.as_micros() as usize;
    tms.vm_write(Tms {
        tms_utime: utime,
        tms_stime: stime,
        tms_cutime: utime,
        tms_cstime: stime,
    })?;
    Ok(nanos_to_ticks(monotonic_time_nanos()) as _)
}

pub fn sys_getitimer(which: i32, value: *mut itimerval) -> AxResult<isize> {
    let ty = ITimerType::from_repr(which).ok_or(AxError::InvalidInput)?;
    let curr = current();
    crate::task::poll_timer(&curr);
    let (it_interval, it_value) = curr.as_thread().time.borrow().get_itimer(ty);

    value.vm_write(itimerval {
        it_interval: timeval::from_time_value(it_interval),
        it_value: timeval::from_time_value(it_value),
    })?;
    Ok(0)
}

pub fn sys_setitimer(
    which: i32,
    new_value: *const itimerval,
    old_value: *mut itimerval,
) -> AxResult<isize> {
    let ty = ITimerType::from_repr(which).ok_or(AxError::InvalidInput)?;
    let curr = current();

    let (interval, remained) = match new_value.nullable() {
        Some(new_value) => {
            // FIXME: AnyBitPattern
            let new_value = unsafe { new_value.vm_read_uninit()?.assume_init() };
            (
                new_value.it_interval.try_into_time_value()?.as_nanos() as usize,
                new_value.it_value.try_into_time_value()?.as_nanos() as usize,
            )
        }
        None => (0, 0),
    };

    debug!("sys_setitimer <= type: {ty:?}, interval: {interval:?}, remained: {remained:?}");

    let thr = curr.as_thread();
    crate::task::poll_timer(&curr);
    let (old, cpu_armed, real_armed) = {
        let mut time = thr.time.borrow_mut();
        let (old, _) = time.set_itimer(ty, interval, remained);
        (old, time.any_cpu_armed(), time.real_armed())
    };
    if cpu_armed || real_armed {
        thr.timer_state.store(
            crate::task::TimerState::Kernel as u8,
            core::sync::atomic::Ordering::Relaxed,
        );
    }
    thr.timers_armed
        .store(cpu_armed, core::sync::atomic::Ordering::Relaxed);
    thr.real_timer_armed
        .store(real_armed, core::sync::atomic::Ordering::Relaxed);
    if ty == ITimerType::Real {
        crate::task::arm_real_timer(&curr, remained, true);
    }

    if let Some(old_value) = old_value.nullable() {
        old_value.vm_write(itimerval {
            it_interval: timeval::from_time_value(old.0),
            it_value: timeval::from_time_value(old.1),
        })?;
    }
    Ok(0)
}
