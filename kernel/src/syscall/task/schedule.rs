use axerrno::{AxError, AxResult};
use axhal::time::TimeValue;
use axtask::{AxCpuMask, AxTaskRef, current};
use linux_raw_sys::general::{
    __kernel_clockid_t, CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_REALTIME, PRIO_PGRP, PRIO_PROCESS,
    PRIO_USER, SCHED_FIFO, SCHED_RR, TIMER_ABSTIME, timespec,
};
use starry_vm::{VmMutPtr, VmPtr, vm_load, vm_write_slice};

use crate::{
    task::{AsThread, TimerState, account_timer_state, get_process_data, get_process_group, get_task},
    time::TimeValueLike,
};

pub fn sys_sched_yield() -> AxResult<isize> {
    axtask::yield_now();
    Ok(0)
}

// The timer runtime programs hardware using nanoseconds. Limit the absolute
// deadline to the signed nanosecond range used for Linux timers.
fn timer_deadline(end: TimeValue) -> TimeValue {
    end.min(TimeValue::from_nanos(i64::MAX as u64))
}

// An idle wait can keep the current stack, so a context switch alone
// cannot delimit the sleep. Close both intervals on interruption too.
fn sleep_interruptible_until(deadline: TimeValue) -> Result<(), axtask::future::Interrupted> {
    let task = current();
    let thr = task.as_thread();
    // For latency-constrained real-time sleeps, reserve a small scheduling
    // lead for timer delivery and dispatch. Only the wakeup moves; the
    // caller's original wall-clock deadline remains the completion barrier.
    const LEAD: TimeValue = TimeValue::from_micros(2);
    let prepare = axtask::SINGLE_CPU && task.is_realtime()
        && axtask::future::cpu_latency_us() <= 500
        && axhal::asm::irqs_enabled()
        && deadline.saturating_sub(axhal::time::wall_time()) >= TimeValue::from_micros(24);
    let wake = if prepare { deadline.saturating_sub(LEAD) } else { deadline };
    account_timer_state(&task, thr, TimerState::None);
    let result = axtask::future::sleep_interruptible_until(wake);
    // Charge the polling tail as kernel CPU time. No run queue or IRQ
    // guard crosses it. Signals and higher priority tasks can still run.
    account_timer_state(&task, thr, TimerState::Kernel);
    result?;
    if prepare {
        while axhal::time::wall_time() < deadline {
            if task.take_interrupt() {
                return Err(axtask::future::Interrupted);
            }
            core::hint::spin_loop();
        }
    }
    Ok(())
}

/// Wait for a relative interval. Compute the deadline before registering the
/// task, so setup time is included and a signal reports the correct remainder.
fn sleep_relative(req: TimeValue, rem: *mut timespec) -> AxResult<isize> {
    if req.is_zero() {
        return Ok(0);
    }
    let deadline = timer_deadline(axhal::time::wall_time().saturating_add(req));
    if sleep_interruptible_until(deadline).is_err() {
        let remaining = deadline.saturating_sub(axhal::time::wall_time());
        if !remaining.is_zero() {
            if let Some(rem) = rem.nullable() {
                rem.vm_write(timespec::from_time_value(remaining))?;
            }
            return Err(AxError::Interrupted);
        }
    }
    Ok(0)
}

/// Sleep some nanoseconds.
pub fn sys_nanosleep(req: *const timespec, rem: *mut timespec) -> AxResult<isize> {
    // FIXME: AnyBitPattern
    let req = unsafe { req.vm_read_uninit()?.assume_init() }.try_into_time_value()?;
    sleep_relative(req, rem)
}

pub fn sys_clock_nanosleep(
    clock_id: __kernel_clockid_t,
    flags: u32,
    req: *const timespec,
    rem: *mut timespec,
) -> AxResult<isize> {
    let realtime = match clock_id as u32 {
        CLOCK_REALTIME => true,
        // With no suspend support these clocks share the same time base.
        CLOCK_MONOTONIC | CLOCK_BOOTTIME => false,
        _ => return Err(AxError::InvalidInput),
    };
    // FIXME: AnyBitPattern
    let req = unsafe { req.vm_read_uninit()?.assume_init() }.try_into_time_value()?;
    if flags & TIMER_ABSTIME == 0 {
        return sleep_relative(req, rem);
    }

    let deadline = timer_deadline(if realtime {
        req
    } else {
        req.saturating_add(TimeValue::from_nanos(axhal::time::epochoffset_nanos()))
    });
    // An already-reached absolute deadline requires no waiter or hardware IRQ.
    if deadline > axhal::time::wall_time()
        && sleep_interruptible_until(deadline).is_err()
        && deadline > axhal::time::wall_time()
    {
        return Err(AxError::Interrupted);
    }
    Ok(0)
}

pub fn sys_sched_getaffinity(pid: i32, cpusetsize: usize, user_mask: *mut u8) -> AxResult<isize> {
    if cpusetsize * 8 < axhal::cpu_num() {
        return Err(AxError::InvalidInput);
    }

    // TODO: support other threads
    if pid != 0 {
        return Err(AxError::OperationNotPermitted);
    }

    let mask = current().cpumask();
    let mask_bytes = mask.as_bytes();

    vm_write_slice(user_mask, mask_bytes)?;

    Ok(mask_bytes.len() as _)
}

pub fn sys_sched_setaffinity(
    _pid: i32,
    cpusetsize: usize,
    user_mask: *const u8,
) -> AxResult<isize> {
    let size = cpusetsize.min(axhal::cpu_num().div_ceil(8));
    let user_mask = vm_load(user_mask, size)?;
    let mut cpu_mask = AxCpuMask::new();

    for i in 0..(size * 8).min(axhal::cpu_num()) {
        if user_mask[i / 8] & (1 << (i % 8)) != 0 {
            cpu_mask.set(i, true);
        }
    }

    // TODO: support other threads
    axtask::set_current_affinity(cpu_mask);

    Ok(0)
}

/// `struct sched_param` carries a single `int` on Linux, so the pointer is
/// read and written as `i32`.
const SCHED_RESET_ON_FORK: i32 = 0x4000_0000;

/// Normal time-sharing policy. It is 0 on Linux, but `linux_raw_sys` does
/// not export it, so it is defined here.
const SCHED_OTHER: u32 = 0;

fn task_for_sched_call(pid: i32) -> AxResult<AxTaskRef> {
    get_task(pid as _)
}

pub fn sys_sched_getscheduler(pid: i32) -> AxResult<isize> {
    let task = task_for_sched_call(pid)?;
    let mut policy = match task.sched_policy() {
        axtask::SCHED_FIFO => SCHED_FIFO,
        axtask::SCHED_RR => SCHED_RR,
        _ => SCHED_OTHER,
    } as i32;
    if task.sched_reset_on_fork() {
        policy |= SCHED_RESET_ON_FORK;
    }
    Ok(policy as isize)
}

pub fn sys_sched_setscheduler(pid: i32, policy: i32, param: *const i32) -> AxResult<isize> {
    let reset_on_fork = (policy & SCHED_RESET_ON_FORK) != 0;
    let policy = policy & !SCHED_RESET_ON_FORK;
    let prio = match param.nullable() {
        Some(p) => p.vm_read()?,
        None => 0,
    };

    let (kernel_policy, kernel_prio) = match policy as u32 {
        SCHED_FIFO => {
            if !(1..=99).contains(&prio) {
                return Err(AxError::InvalidInput);
            }
            (axtask::SCHED_FIFO, prio as u8)
        }
        SCHED_RR => {
            if !(1..=99).contains(&prio) {
                return Err(AxError::InvalidInput);
            }
            (axtask::SCHED_RR, prio as u8)
        }
        SCHED_OTHER => {
            if prio != 0 {
                return Err(AxError::InvalidInput);
            }
            (axtask::SCHED_OTHER, 0)
        }
        _ => return Err(AxError::InvalidInput),
    };

    let task = task_for_sched_call(pid)?;
    if kernel_policy != axtask::SCHED_OTHER && !task.is_realtime() {
        axtask::drain_before_realtime();
    }
    axtask::set_task_sched_param(&task, kernel_policy, kernel_prio, reset_on_fork);
    Ok(0)
}

pub fn sys_sched_getparam(pid: i32, param: *mut i32) -> AxResult<isize> {
    let task = task_for_sched_call(pid)?;
    if let Some(p) = param.nullable() {
        p.vm_write(task.rt_priority() as i32)?;
    }
    Ok(0)
}

pub fn sys_getpriority(which: u32, who: u32) -> AxResult<isize> {
    debug!("sys_getpriority <= which: {which}, who: {who}");

    match which {
        PRIO_PROCESS => {
            if who != 0 {
                let _proc = get_process_data(who)?;
            }
            Ok(20)
        }
        PRIO_PGRP => {
            if who != 0 {
                let _pg = get_process_group(who)?;
            }
            Ok(20)
        }
        PRIO_USER => {
            if who == 0 {
                Ok(20)
            } else {
                Err(AxError::NoSuchProcess)
            }
        }
        _ => Err(AxError::InvalidInput),
    }
}
