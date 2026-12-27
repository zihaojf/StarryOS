//! Structures and functions for user space.

use core::ops::{Deref, DerefMut};

use loongArch64::register::{
    badi, badv,
    estat::{self, Exception, Trap},
};
use memory_addr::VirtAddr;

use crate::{trap::PageFaultFlags, TrapFrame};

pub use crate::uspace_common::{
    ExceptionKind, FastSyscallFn, FastSyscallRet, ReturnReason, init_fast_clock,
};

/// Context to enter user space.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct UserContext(TrapFrame);

impl UserContext {
    /// Creates a new context with the given entry point, user stack pointer,
    /// and the argument.
    pub fn new(entry: usize, ustack_top: VirtAddr, arg0: usize) -> Self {
        let mut trap_frame = TrapFrame::default();
        const PPLV_UMODE: usize = 0b11;
        const PIE: usize = 1 << 2;
        trap_frame.regs.sp = ustack_top.as_usize();
        trap_frame.era = entry;
        trap_frame.prmd = PPLV_UMODE | PIE;
        trap_frame.regs.a0 = arg0;
        Self(trap_frame)
    }

    /// Discard the old image's FP and LSX state after a successful exec.
    ///
    /// # Safety
    /// The running task's context must be pinned and interrupts masked.
    pub unsafe fn reset_fp_on_exec(&mut self, ctx: &mut super::TaskContext) {
        #[cfg(feature = "fp-simd")]
        {
            // Clear the saved image as well as disabling the live registers.
            // A switch before first use will reinstall this same image in KS1.
            debug_assert!(!crate::asm::irqs_enabled());
            ctx.fpu = Default::default();
            unsafe {
                core::arch::asm!(
                    "csrwr {image}, 0x31",
                    "csrxchg $zero, {mask}, 0x2",
                    image = inout(reg) &ctx.fpu => _,
                    mask = in(reg) 3usize,
                    options(nostack),
                );
            }
        }
    }

    /// Enter user space.
    ///
    /// It restores the user registers and jumps to the user entry point
    /// (saved in `sepc`).
    ///
    /// This function returns when an exception or syscall occurs.
    #[inline(always)]
    pub fn run(&mut self) -> ReturnReason {
        Self::set_run_irqs(false);
        // SAFETY: kernel interrupts stay masked until the return below.
        let reason = unsafe { self.run_irq_off() };
        Self::set_run_irqs(true);
        reason
    }

    /// Run to the next trap, leaving kernel interrupts disabled.
    ///
    /// # Safety
    /// The caller must hold local IRQ exclusion. User mode restores PIE
    /// from the saved PRMD on each entry.
    #[inline(always)]
    pub unsafe fn run_irq_off(&mut self) -> ReturnReason {
        debug_assert!(!crate::asm::irqs_enabled());
        extern "C" {
            fn enter_user(uctx: &mut UserContext) -> usize;
        }

        // A fault while probing a syscall argument can replace ESTAT.
        // The entry path returns a nonzero marker for the saved syscall.
        if unsafe { enter_user(self) } != 0 {
            self.era += 4;
            return ReturnReason::Syscall;
        }

        let estat = estat::read();

        match estat.cause() {
            Trap::Exception(Exception::Syscall) => {
                self.era += 4;
                ReturnReason::Syscall
            }
            cause => Self::handle_non_syscall(cause),
        }
    }

    /// Run to the next trap, dispatching eligible syscalls in place via `handler`
    /// without spilling/reloading kernel or user callee-saved registers.
    ///
    /// # Safety
    /// Same as [`Self::run_irq_off`], plus `handler` must follow the C ABI and
    /// never switch tasks, enable interrupts, or mutate `uctx` directly.
    #[inline(always)]
    pub unsafe fn run_irq_off_fast(
        &mut self,
        handler: FastSyscallFn,
        ctx: usize,
    ) -> ReturnReason {
        debug_assert!(!crate::asm::irqs_enabled());
        extern "C" {
            fn enter_user_fast(
                uctx: &mut UserContext,
                handler: FastSyscallFn,
                ctx: usize,
            ) -> usize;
        }

        let from_fast_syscall = unsafe { enter_user_fast(self, handler, ctx) };
        if from_fast_syscall != 0 {
            self.era += 4;
            return ReturnReason::Syscall;
        }

        let estat = estat::read();

        match estat.cause() {
            Trap::Exception(Exception::Syscall) => {
                self.era += 4;
                ReturnReason::Syscall
            }
            cause => Self::handle_non_syscall(cause),
        }
    }

    // Only CRMD.IE changes, with the same compiler memory barrier as
    // kernel_guard's local_irq_save_and_disable and local_irq_restore.
    #[inline(always)]
    fn set_run_irqs(enabled: bool) {
        const IE: usize = 1 << 2;
        let value = if enabled { IE } else { 0 };
        unsafe {
            core::arch::asm!(
                "csrxchg {}, $r12, 0x0",
                inout(reg) value => _,
                in("$r12") IE,
                options(nostack),
            );
        }
    }

    // Keep all exception priority decisions in Estat::cause, including
    // TLB refill and machine errors. IRQs remain disabled during dispatch.
    #[inline(never)]
    fn handle_non_syscall(cause: Trap) -> ReturnReason {
        match cause {
            Trap::Interrupt(_) => {
                super::trap::dispatch_pending_irqs();
                ReturnReason::Interrupt
            }
            Trap::Exception(Exception::LoadPageFault) => {
                let vaddr = va!(badv::read().vaddr());
                let asid = loongArch64::register::asid::read().asid();
                page_table_multiarch::loongarch64::LA64MetaData::flush_invalid_user_page(asid, vaddr);
                ReturnReason::PageFault(vaddr, PageFaultFlags::READ | PageFaultFlags::USER)
            }
            Trap::Exception(Exception::PageNonReadableFault) => {
                ReturnReason::PageFault(va!(badv::read().vaddr()), PageFaultFlags::READ | PageFaultFlags::USER)
            }
            Trap::Exception(Exception::StorePageFault) => {
                let vaddr = va!(badv::read().vaddr());
                let asid = loongArch64::register::asid::read().asid();
                page_table_multiarch::loongarch64::LA64MetaData::flush_invalid_user_page(asid, vaddr);
                ReturnReason::PageFault(vaddr, PageFaultFlags::WRITE | PageFaultFlags::USER)
            }
            Trap::Exception(Exception::PageModifyFault) => {
                ReturnReason::PageFault(va!(badv::read().vaddr()), PageFaultFlags::WRITE | PageFaultFlags::USER)
            }
            Trap::Exception(Exception::FetchPageFault) => {
                let vaddr = va!(badv::read().vaddr());
                let asid = loongArch64::register::asid::read().asid();
                page_table_multiarch::loongarch64::LA64MetaData::flush_invalid_user_page(asid, vaddr);
                ReturnReason::PageFault(vaddr, PageFaultFlags::EXECUTE | PageFaultFlags::USER)
            }
            Trap::Exception(Exception::PageNonExecutableFault) => {
                ReturnReason::PageFault(va!(badv::read().vaddr()), PageFaultFlags::EXECUTE | PageFaultFlags::USER)
            }
            Trap::Exception(e) => ReturnReason::Exception(ExceptionInfo {
                e,
                badv: badv::read().vaddr(),
                badi: badi::read().inst(),
            }),
            _ => ReturnReason::Unknown,
        }
    }
}

impl Deref for UserContext {
    type Target = TrapFrame;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for UserContext {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Information about an exception that occurred in user space.
#[derive(Debug, Clone, Copy)]
pub struct ExceptionInfo {
    /// The raw exception.
    pub e: Exception,
    /// The faulting address (from `badv`).
    pub badv: usize,
    /// The instruction causing the fault (from `badi`).
    pub badi: u32,
}

impl ExceptionInfo {
    /// Returns a generalized kind of this exception.
    pub fn kind(&self) -> ExceptionKind {
        match self.e {
            Exception::Breakpoint => ExceptionKind::Breakpoint,
            Exception::InstructionNotExist | Exception::InstructionPrivilegeIllegal => {
                ExceptionKind::IllegalInstruction
            }
            Exception::AddressNotAligned => ExceptionKind::Misaligned,
            _ => ExceptionKind::Other,
        }
    }
}
