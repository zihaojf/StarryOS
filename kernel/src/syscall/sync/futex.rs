use core::sync::atomic::Ordering;

use axerrno::{AxError, AxResult, LinuxError};
use axhal::time::{TimeValue, epochoffset_nanos, wall_time};
use axtask::current;
use linux_raw_sys::general::{
    FUTEX_CLOCK_REALTIME, FUTEX_CMD_MASK, FUTEX_CMP_REQUEUE, FUTEX_PRIVATE_FLAG, FUTEX_REQUEUE,
    FUTEX_WAIT, FUTEX_WAIT_BITSET, FUTEX_WAKE, FUTEX_WAKE_BITSET, robust_list_head, timespec,
};
use starry_vm::{VmMutPtr, VmPtr};

use crate::{
    task::{
        AsThread, FutexEntry, FutexKey, futex_table_for, get_task, has_shared_futex_tables,
    },
    time::TimeValueLike,
};

fn wait_futex(
    futex: &FutexEntry,
    uaddr: *const u32,
    value: u32,
    bitset: u32,
    deadline: Option<TimeValue>,
) -> AxResult<isize> {
    if !futex
        .wq
        .wait_if(bitset, deadline, || uaddr.vm_read() == Ok(value))?
    {
        return Err(AxError::WouldBlock);
    }

    if futex.owner_dead.swap(false, Ordering::SeqCst) {
        Err(AxError::from(LinuxError::EOWNERDEAD))
    } else {
        Ok(0)
    }
}

fn assert_unsigned(value: u32) -> AxResult<u32> {
    if (value as i32) < 0 {
        Err(AxError::InvalidInput)
    } else {
        Ok(value)
    }
}

pub fn sys_futex(
    uaddr: *const u32,
    futex_op: u32,
    value: u32,
    timeout: *const timespec,
    uaddr2: *mut u32,
    value3: u32,
) -> AxResult<isize> {
    debug!(
        "sys_futex <= uaddr: {uaddr:?}, futex_op: {futex_op}, value: {value}, uaddr2: {uaddr2:?}, \
         value3: {value3}",
    );

    let key_for = |address: usize| {
        if futex_op & FUTEX_PRIVATE_FLAG != 0 {
            FutexKey::Private { address }
        } else {
            FutexKey::new_current(address)
        }
    };

    let command = futex_op & (FUTEX_CMD_MASK as u32);
    if futex_op & FUTEX_CLOCK_REALTIME != 0 && command != FUTEX_WAIT_BITSET {
        // WAIT_BITSET is the only implemented operation with a clock selector.
        return Err(AxError::from(LinuxError::ENOSYS));
    }
    // Atomic futex words must be naturally aligned before reading the
    // value or deriving a key, including on a fast-path fallback.
    if matches!(command, FUTEX_WAIT | FUTEX_WAIT_BITSET | FUTEX_WAKE | FUTEX_WAKE_BITSET
        | FUTEX_REQUEUE | FUTEX_CMP_REQUEUE) && !uaddr.is_aligned()
        || matches!(command, FUTEX_REQUEUE | FUTEX_CMP_REQUEUE) && !uaddr2.is_aligned()
    {
        return Err(AxError::InvalidInput);
    }
    let bitset = match command {
        FUTEX_WAIT_BITSET | FUTEX_WAKE_BITSET if value3 == 0 => return Err(AxError::InvalidInput),
        FUTEX_WAIT_BITSET | FUTEX_WAKE_BITSET => value3,
        _ => u32::MAX,
    };
    match command {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let deadline = if let Some(ts) = timeout.nullable() {
                let ts = unsafe { ts.vm_read_uninit()?.assume_init() }.try_into_time_value()?;
                // The timer queue uses absolute wall time. WAIT takes an interval;
                // WAIT_BITSET takes an absolute time on the selected clock.
                let end = if command == FUTEX_WAIT {
                    wall_time().saturating_add(ts)
                } else if futex_op & FUTEX_CLOCK_REALTIME != 0 {
                    ts
                } else {
                    ts.saturating_add(TimeValue::from_nanos(epochoffset_nanos()))
                };
                Some(end.min(TimeValue::from_nanos(i64::MAX as u64)))
            } else {
                None
            };
            if uaddr.vm_read()? != value {
                return Err(AxError::WouldBlock);
            }

            if futex_op & FUTEX_PRIVATE_FLAG != 0 {
                let curr = current();
                let memory = curr.as_thread().proc_data.memory();
                let futex = memory.futex_table
                    .get_or_insert_addr(uaddr.addr());
                wait_futex(&futex, uaddr, value, bitset, deadline)
            } else {
                let key = key_for(uaddr.addr());
                let futex_table = futex_table_for(&key);
                let futex = futex_table.get_or_insert(&key);
                wait_futex(&futex, uaddr, value, bitset, deadline)
            }
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => {
            let count = if (futex_op & FUTEX_PRIVATE_FLAG != 0) || !has_shared_futex_tables() {
                current()
                    .as_thread()
                    .proc_data
                    .memory()
                    .futex_table
                    .get_addr(uaddr.addr())
                    .map_or(0, |futex| futex.wq.wake(value as _, bitset))
            } else {
                let key = key_for(uaddr.addr());
                let futex_table = futex_table_for(&key);
                futex_table
                    .get(&key)
                    .map_or(0, |futex| futex.wq.wake(value as _, bitset))
            };
            // The wake path requests preemption for higher-priority tasks.
            // The common syscall return honors that request.
            Ok(count as _)
        }
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
            assert_unsigned(value)?;
            if command == FUTEX_CMP_REQUEUE && uaddr.vm_read()? != value3 {
                return Err(AxError::WouldBlock);
            }
            let value2 = assert_unsigned(timeout.addr() as u32)?;

            let key = key_for(uaddr.addr());
            let futex_table = futex_table_for(&key);
            let futex = futex_table.get(&key);
            let key2 = key_for(uaddr2.addr());
            let table2 = futex_table_for(&key2);
            let futex2 = table2.get_or_insert(&key2);

            let mut count = 0;
            if let Some(futex) = futex {
                count = futex.wq.wake(value as _, u32::MAX);
                if count == value as usize {
                    count += futex.wq.requeue(value2 as _, &futex2.wq) as usize;
                }
            }
            Ok(count as _)
        }
        _ => Err(AxError::Unsupported),
    }
}

pub fn sys_get_robust_list(
    tid: u32,
    head: *mut *const robust_list_head,
    size: *mut usize,
) -> AxResult<isize> {
    let task = get_task(tid)?;
    head.vm_write(task.as_thread().robust_list_head() as _)?;
    size.vm_write(size_of::<robust_list_head>())?;

    Ok(0)
}

pub fn sys_set_robust_list(head: *const robust_list_head, size: usize) -> AxResult<isize> {
    if size != size_of::<robust_list_head>() {
        return Err(AxError::InvalidInput);
    }
    current().as_thread().set_robust_list_head(head.addr());

    Ok(0)
}
