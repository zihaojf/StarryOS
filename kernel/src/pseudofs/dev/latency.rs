//! CPU wake-up latency requests, in microseconds.

use alloc::collections::BTreeMap;
use core::{
    any::Any,
    sync::atomic::{AtomicI32, Ordering},
};

use axerrno::AxError;
use axfs_ng_vfs::{NodeFlags, VfsResult};
use axtask::future::{DEFAULT_CPU_LATENCY_US, cpu_latency_us, set_cpu_latency_us};

use crate::{pseudofs::DeviceOps, task::NoPreemptRwLock};

// Only open, write and final release change this multiset. Timer and idle
// paths read the scalar minimum without entering this critical section.
static REQUESTS: NoPreemptRwLock<BTreeMap<i32, usize>> = NoPreemptRwLock::new(BTreeMap::new());

const INACTIVE: i32 = -1;

pub(crate) struct CpuDmaLatency(AtomicI32);

impl CpuDmaLatency {
    pub fn new() -> Self {
        Self(AtomicI32::new(INACTIVE))
    }

    pub fn open() -> Self {
        let request = Self::new();
        request.update(DEFAULT_CPU_LATENCY_US);
        request
    }

    fn update(&self, value: i32) {
        let mut requests = REQUESTS.write();
        let old = self.0.load(Ordering::Relaxed);
        if old == value {
            return;
        }
        self.0.store(value, Ordering::Relaxed);
        if old != INACTIVE {
            let count = requests.get_mut(&old).unwrap();
            *count -= 1;
            if *count == 0 {
                requests.remove(&old);
            }
        }
        if value != INACTIVE {
            *requests.entry(value).or_default() += 1;
        }
        let minimum = requests.first_key_value().map_or(DEFAULT_CPU_LATENCY_US, |(&v, _)| v);
        set_cpu_latency_us(minimum);
    }
}

impl Drop for CpuDmaLatency {
    fn drop(&mut self) {
        if *self.0.get_mut() != INACTIVE {
            self.update(INACTIVE);
        }
    }
}

fn parse(buf: &[u8]) -> VfsResult<i32> {
    if let Ok(bytes) = buf.try_into() {
        return Ok(i32::from_ne_bytes(bytes));
    }
    let text = core::str::from_utf8(buf).map_err(|_| AxError::InvalidInput)?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    let negative = text.starts_with('-');
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let digits = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
        .unwrap_or(digits);
    if digits.starts_with(['+', '-']) {
        return Err(AxError::InvalidInput);
    }
    let value = i64::from_str_radix(digits, 16).map_err(|_| AxError::InvalidInput)?;
    i32::try_from(if negative { -value } else { value }).map_err(|_| AxError::OutOfRange)
}

impl DeviceOps for CpuDmaLatency {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let value = cpu_latency_us().to_ne_bytes();
        let tail = value.get(offset as usize..).unwrap_or_default();
        let n = tail.len().min(buf.len());
        buf[..n].copy_from_slice(&tail[..n]);
        Ok(n)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.0.load(Ordering::Relaxed) == INACTIVE {
            return Err(AxError::BadFileDescriptor);
        }
        match parse(buf)? {
            -1 => self.update(DEFAULT_CPU_LATENCY_US),
            n if n >= 0 => self.update(n),
            _ => {}
        }
        Ok(buf.len())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::POLL_ALWAYS_READY
    }
}
