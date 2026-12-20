use axerrno::{AxError, AxResult};
use axhal::time::TimeValue;
use linux_raw_sys::general::{
    __kernel_old_timespec, __kernel_old_timeval, __kernel_sock_timeval, __kernel_timespec,
    timespec, timeval,
};

/// A helper trait for converting from and to `TimeValue`.
pub trait TimeValueLike {
    /// Converts from `TimeValue`.
    fn from_time_value(tv: TimeValue) -> Self;

    /// Tries to convert into `TimeValue`.
    fn try_into_time_value(self) -> AxResult<TimeValue>;
}

impl TimeValueLike for TimeValue {
    fn from_time_value(tv: TimeValue) -> Self {
        tv
    }

    fn try_into_time_value(self) -> AxResult<TimeValue> {
        Ok(self)
    }
}

// Only the kernel buffer must be naturally aligned. Read the user ABI as
// bytes so a mapped time value works at the same offsets on a resident
// hit, after a page fault, or when there is pending signal work.
#[cfg(target_pointer_width = "64")]
#[inline]
pub(crate) fn decode_timespec(bytes: [u8; 16]) -> AxResult<TimeValue> {
    const { assert!(size_of::<timespec>() == 16) };
    timespec {
        tv_sec: i64::from_ne_bytes(bytes[..8].try_into().unwrap()) as _,
        tv_nsec: i64::from_ne_bytes(bytes[8..].try_into().unwrap()) as _,
    }
    .try_into_time_value()
}

#[cfg(target_pointer_width = "64")]
#[inline]
pub(crate) fn encode_timespec(tv: TimeValue) -> [u8; 16] {
    const { assert!(size_of::<timespec>() == 16) };
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&tv.as_secs().to_ne_bytes());
    bytes[8..].copy_from_slice(&u64::from(tv.subsec_nanos()).to_ne_bytes());
    bytes
}

#[inline]
pub(crate) fn read_timespec(src: *const timespec) -> AxResult<TimeValue> {
    use starry_vm::VmPtr;
    #[cfg(target_pointer_width = "64")]
    return decode_timespec(src.cast::<[u8; 16]>().vm_read()?);
    #[cfg(not(target_pointer_width = "64"))]
    // SAFETY: this ABI structure consists solely of signed integers.
    unsafe { src.vm_read_uninit()?.assume_init() }.try_into_time_value()
}

#[inline]
pub(crate) fn write_timespec(dst: *mut timespec, tv: TimeValue) -> AxResult<()> {
    use starry_vm::VmMutPtr;
    #[cfg(target_pointer_width = "64")]
    dst.cast::<[u8; 16]>().vm_write(encode_timespec(tv))?;
    #[cfg(not(target_pointer_width = "64"))]
    dst.vm_write(timespec::from_time_value(tv))?;
    Ok(())
}

impl TimeValueLike for timespec {
    fn from_time_value(tv: TimeValue) -> Self {
        Self {
            tv_sec: tv.as_secs() as _,
            tv_nsec: tv.subsec_nanos() as _,
        }
    }

    fn try_into_time_value(self) -> AxResult<TimeValue> {
        if self.tv_nsec < 0 || self.tv_nsec > 999_999_999 || self.tv_sec < 0 {
            return Err(AxError::InvalidInput);
        }
        Ok(TimeValue::new(self.tv_sec as u64, self.tv_nsec as u32))
    }
}

impl TimeValueLike for __kernel_timespec {
    fn from_time_value(tv: TimeValue) -> Self {
        Self {
            tv_sec: tv.as_secs() as _,
            tv_nsec: tv.subsec_nanos() as _,
        }
    }

    fn try_into_time_value(self) -> AxResult<TimeValue> {
        if self.tv_nsec < 0 || self.tv_nsec > 999_999_999 || self.tv_sec < 0 {
            return Err(AxError::InvalidInput);
        }
        Ok(TimeValue::new(self.tv_sec as u64, self.tv_nsec as u32))
    }
}

impl TimeValueLike for __kernel_old_timespec {
    fn from_time_value(tv: TimeValue) -> Self {
        Self {
            tv_sec: tv.as_secs() as _,
            tv_nsec: tv.subsec_nanos() as _,
        }
    }

    fn try_into_time_value(self) -> AxResult<TimeValue> {
        if self.tv_nsec < 0 || self.tv_nsec > 999_999_999 || self.tv_sec < 0 {
            return Err(AxError::InvalidInput);
        }
        Ok(TimeValue::new(self.tv_sec as u64, self.tv_nsec as u32))
    }
}

impl TimeValueLike for timeval {
    fn from_time_value(tv: TimeValue) -> Self {
        Self {
            tv_sec: tv.as_secs() as _,
            tv_usec: tv.subsec_micros() as _,
        }
    }

    fn try_into_time_value(self) -> AxResult<TimeValue> {
        if self.tv_usec < 0 || self.tv_usec > 999_999 || self.tv_sec < 0 {
            return Err(AxError::InvalidInput);
        }
        Ok(TimeValue::new(
            self.tv_sec as u64,
            self.tv_usec as u32 * 1000,
        ))
    }
}

impl TimeValueLike for __kernel_old_timeval {
    fn from_time_value(tv: TimeValue) -> Self {
        Self {
            tv_sec: tv.as_secs() as _,
            tv_usec: tv.subsec_micros() as _,
        }
    }

    fn try_into_time_value(self) -> AxResult<TimeValue> {
        if self.tv_usec < 0 || self.tv_usec > 999_999 || self.tv_sec < 0 {
            return Err(AxError::InvalidInput);
        }
        Ok(TimeValue::new(
            self.tv_sec as u64,
            self.tv_usec as u32 * 1000,
        ))
    }
}

impl TimeValueLike for __kernel_sock_timeval {
    fn from_time_value(tv: TimeValue) -> Self {
        Self {
            tv_sec: tv.as_secs() as _,
            tv_usec: tv.subsec_micros() as _,
        }
    }

    fn try_into_time_value(self) -> AxResult<TimeValue> {
        if self.tv_usec < 0 || self.tv_usec > 999_999 || self.tv_sec < 0 {
            return Err(AxError::InvalidInput);
        }
        Ok(TimeValue::new(
            self.tv_sec as u64,
            self.tv_usec as u32 * 1000,
        ))
    }
}
