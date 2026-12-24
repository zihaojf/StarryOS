use core::sync::atomic::{AtomicU64, Ordering};
use memory_addr::VirtAddr;

use crate::{trap::PageFaultFlags, uspace::ExceptionInfo, TrapFrame};

/// Nanoseconds per hardware timer tick for in-assembly `clock_gettime`.
#[unsafe(no_mangle)]
pub static FAST_CLOCK_NANOS_PER_TICK: AtomicU64 = AtomicU64::new(0);

/// Wall-clock offset (ns) added to monotonic nanoseconds for `CLOCK_REALTIME`.
#[unsafe(no_mangle)]
pub static FAST_CLOCK_WALL_OFFSET_NS: AtomicU64 = AtomicU64::new(0);

/// Initialize the hardware timer parameters used by in-assembly `clock_gettime`.
pub fn init_fast_clock(nanos_per_tick: u64, wall_offset_ns: u64) {
    FAST_CLOCK_WALL_OFFSET_NS.store(wall_offset_ns, Ordering::Relaxed);
    FAST_CLOCK_NANOS_PER_TICK.store(nanos_per_tick, Ordering::Release);
}

/// Return value of an in-place fast syscall handler invoked directly from trap assembly.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FastSyscallRet {
    /// Syscall return value placed in user `a0` when `handled != 0`.
    pub retval: usize,
    /// Non-zero if the syscall completed in place; zero to fall back to full TrapFrame.
    pub handled: usize,
}

/// Fast syscall callback invoked directly from trap assembly with user callee-saved
/// registers live and preserved by the C calling convention.
pub type FastSyscallFn = unsafe extern "C" fn(
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    nr: usize,
    ctx: usize,
) -> FastSyscallRet;

/// A reason as to why the control of the CPU is returned from
/// the user space to the kernel.
#[derive(Debug, Clone, Copy)]
pub enum ReturnReason {
    /// An interrupt.
    Interrupt,
    /// A system call.
    Syscall,
    /// A page fault.
    PageFault(VirtAddr, PageFaultFlags),
    /// Other kinds of exceptions.
    Exception(ExceptionInfo),
    /// Unknown reason.
    Unknown,
}

/// A generalized kind for [`ExceptionInfo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExceptionKind {
    /// A breakpoint exception.
    Breakpoint,
    /// An illegal instruction exception.
    IllegalInstruction,
    /// A misaligned access exception.
    Misaligned,
    /// Other kinds of exceptions.
    Other,
}

#[repr(C)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ExceptionTableEntry {
    from: usize,
    to: usize,
}

unsafe extern "C" {
    static _ex_table_start: [ExceptionTableEntry; 0];
    static _ex_table_end: [ExceptionTableEntry; 0];
}

impl TrapFrame {
    pub(crate) fn fixup_exception(&mut self) -> bool {
        let entries = unsafe {
            core::slice::from_raw_parts(
                _ex_table_start.as_ptr(),
                _ex_table_end
                    .as_ptr()
                    .offset_from_unsigned(_ex_table_start.as_ptr()),
            )
        };
        match entries.binary_search_by(|e| e.from.cmp(&self.ip())) {
            Ok(entry) => {
                self.set_ip(entries[entry].to);
                true
            }
            Err(_) => false,
        }
    }
}

pub(crate) fn init_exception_table() {
    // Sort exception table
    let ex_table = unsafe {
        core::slice::from_raw_parts_mut(
            _ex_table_start.as_ptr().cast_mut(),
            _ex_table_end
                .as_ptr()
                .offset_from_unsigned(_ex_table_start.as_ptr()),
        )
    };
    ex_table.sort_unstable();
}
