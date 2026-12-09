//! Structures and functions for user space.

use core::ops::{Deref, DerefMut};

use loongArch64::register::{
    badi, badv,
    estat::{self, Exception, Trap},
};
use memory_addr::VirtAddr;

use crate::{trap::PageFaultFlags, TrapFrame};

pub use crate::uspace_common::{ExceptionKind, ReturnReason};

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
    pub fn reset_fp_on_exec(&mut self) {
        #[cfg(feature = "fp-simd")]
        {
            use super::context::FpuState;
            static ZERO: FpuState = FpuState { fp: [0; 32], fcc: [0; 8], fcsr: 0, lsx_upper: [0; 32] };
            let irq_enabled = crate::asm::irqs_enabled();
            crate::asm::disable_irqs();
            unsafe { core::arch::asm!("csrwr $zero, 0x31", options(nostack)) };
            crate::asm::enable_fp();
            crate::asm::enable_lsx();
            ZERO.restore();
            if irq_enabled { crate::asm::enable_irqs(); }
        }
    }

    /// Enter user space.
    ///
    /// It restores the user registers and jumps to the user entry point
    /// (saved in `sepc`).
    ///
    /// This function returns when an exception or syscall occurs.
    pub fn run(&mut self) -> ReturnReason {
        extern "C" {
            fn enter_user(uctx: &mut UserContext);
        }

        crate::asm::disable_irqs();
        unsafe { enter_user(self) };

        let estat = estat::read();

        let ret = match estat.cause() {
            Trap::Interrupt(_) => {
                super::trap::dispatch_pending_irqs();
                ReturnReason::Interrupt
            }
            Trap::Exception(Exception::Syscall) => {
                self.era += 4;
                ReturnReason::Syscall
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
        };

        crate::asm::enable_irqs();
        ret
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
