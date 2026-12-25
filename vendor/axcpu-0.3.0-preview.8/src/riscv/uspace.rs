//! Structures and functions for user space.

use core::ops::{Deref, DerefMut};

use memory_addr::VirtAddr;
#[cfg(feature = "fp-simd")]
use riscv::register::sstatus::FS;
use riscv::register::{scause, sstatus::Sstatus};
use riscv::{
    interrupt::{
        supervisor::{Exception as E, Interrupt as I},
        Trap,
    },
    register::stval,
};

use crate::{trap::PageFaultFlags, GeneralRegisters, TrapFrame};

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
        let mut sstatus = Sstatus::from_bits(0);
        sstatus.set_spie(true); // enable interrupts
        sstatus.set_sum(true); // enable user memory access in supervisor mode
        #[cfg(feature = "fp-simd")]
        sstatus.set_fs(FS::Initial); // set the FPU to initial state

        Self(TrapFrame {
            regs: GeneralRegisters {
                a0: arg0,
                sp: ustack_top.as_usize(),
                ..Default::default()
            },
            sepc: entry,
            sstatus,
        })
    }

    /// Enter user space.
    ///
    /// It restores the user registers and jumps to the user entry point
    /// (saved in `sepc`).
    ///
    /// This function returns when an exception or syscall occurs.
    #[inline(always)]
    pub fn run(&mut self) -> ReturnReason {
        crate::asm::disable_irqs();
        // SAFETY: supervisor interrupts stay masked until the return below.
        let reason = unsafe { self.run_irq_off() };
        crate::asm::enable_irqs();
        reason
    }

    /// Run to the next trap, leaving supervisor interrupts disabled.
    ///
    /// # Safety
    /// The caller must hold local IRQ exclusion. Interrupts in user mode
    /// are controlled independently by the saved SPIE bit.
    #[inline(always)]
    pub unsafe fn run_irq_off(&mut self) -> ReturnReason {
        debug_assert!(!crate::asm::irqs_enabled());
        extern "C" {
            fn enter_user(uctx: &mut UserContext) -> usize;
        }

        loop {
            #[cfg(feature = "fp-simd")]
            let entered_lazy = {
                let pending = super::context::pending_fp_restore();
                if pending != 0 {
                    // After execve, UserContext::new() sets FS=Initial; ensure a
                    // subsequent FP trap clears registers instead of restoring
                    // the pre-exec image.
                    if self.sstatus.fs() == FS::Initial {
                        super::context::set_pending_fp_clear();
                    }
                    self.sstatus.set_fs(FS::Off);
                    true
                } else {
                    if self.sstatus.fs() == FS::Initial
                        && super::context::live_fs(crate::asm::local_asids_enabled()) != FS::Initial
                    {
                        // Returning with FS=Initial must not relabel a previous image's
                        // dirty registers as pristine (in particular after exec).
                        unsafe { riscv::register::sstatus::set_fs(FS::Initial) };
                        crate::FpState::clear();
                        unsafe { riscv::register::sstatus::set_fs(FS::Initial) };
                    }
                    false
                }
            };
            let raw = unsafe { enter_user(self) };
            // Restore logical FS in TrapFrame while in kernel mode so
            // signal frames (handle_signal / rt_sigreturn) never capture FS::Off.
            #[cfg(feature = "fp-simd")]
            if entered_lazy {
                let pending = super::context::pending_fp_restore();
                if pending == super::context::LAZY_FP_CLEAR_SENTINEL {
                    self.sstatus.set_fs(FS::Initial);
                } else if pending != 0 {
                    self.sstatus.set_fs(FS::Clean);
                }
            }
            #[cfg(feature = "fp-simd")]
            if !entered_lazy {
                // Record the hardware FS before handling a preempting IRQ.
                super::context::note_user_fs(self.sstatus.fs());
            }
            if raw == E::UserEnvCall as usize {
                self.sepc += 4;
                break ReturnReason::Syscall;
            }
            if let Some(reason) = self.handle_non_syscall(raw) {
                break reason;
            }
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

        loop {
            #[cfg(feature = "fp-simd")]
            let entered_lazy = {
                let pending = super::context::pending_fp_restore();
                if pending != 0 {
                    // After execve, UserContext::new() sets FS=Initial; ensure a
                    // subsequent FP trap clears registers instead of restoring
                    // the pre-exec image.
                    if self.sstatus.fs() == FS::Initial {
                        super::context::set_pending_fp_clear();
                    }
                    self.sstatus.set_fs(FS::Off);
                    true
                } else {
                    if self.sstatus.fs() == FS::Initial
                        && super::context::live_fs(crate::asm::local_asids_enabled()) != FS::Initial
                    {
                        unsafe { riscv::register::sstatus::set_fs(FS::Initial) };
                        crate::FpState::clear();
                        unsafe { riscv::register::sstatus::set_fs(FS::Initial) };
                    }
                    false
                }
            };
            let raw = unsafe { enter_user_fast(self, handler, ctx) };
            // Restore logical FS in TrapFrame while in kernel mode so
            // signal frames never capture FS::Off.
            #[cfg(feature = "fp-simd")]
            if entered_lazy {
                let pending = super::context::pending_fp_restore();
                if pending == super::context::LAZY_FP_CLEAR_SENTINEL {
                    self.sstatus.set_fs(FS::Initial);
                } else if pending != 0 {
                    self.sstatus.set_fs(FS::Clean);
                }
            }
            #[cfg(feature = "fp-simd")]
            if !entered_lazy {
                super::context::note_user_fs(self.sstatus.fs());
            }
            if raw == E::UserEnvCall as usize {
                self.sepc += 4;
                break ReturnReason::Syscall;
            }
            if let Some(reason) = self.handle_non_syscall(raw) {
                break reason;
            }
        }
    }

    // Keep the interrupt/exception decoder out of the user task loop.
    // IRQs are still disabled. None means lazy FP was restored and the
    // original instruction must be retried without advancing sepc.
    #[inline(never)]
    fn handle_non_syscall(&mut self, raw: usize) -> Option<ReturnReason> {
        let scause = scause::Scause::from_bits(raw);
        if let Ok(cause) = scause.cause().try_into::<I, E>() {
            #[cfg(feature = "fp-simd")]
            if matches!(cause, Trap::Exception(E::IllegalInstruction)) {
                let pending = super::context::take_pending_fp_restore();
                if pending != 0 {
                    unsafe { riscv::register::sstatus::set_fs(FS::Initial) };
                    if pending == super::context::LAZY_FP_CLEAR_SENTINEL {
                        crate::FpState::clear();
                        unsafe { riscv::register::sstatus::set_fs(FS::Initial) };
                        self.sstatus.set_fs(FS::Initial);
                    } else {
                        let fp = unsafe { &*(pending as *const crate::FpState) };
                        fp.restore();
                        unsafe { riscv::register::sstatus::set_fs(FS::Clean) };
                        self.sstatus.set_fs(FS::Clean);
                    }
                    return None;
                }
            }
            Some(match cause {
                Trap::Interrupt(_) => {
                    handle_trap!(IRQ, scause.bits());
                    ReturnReason::Interrupt
                }
                Trap::Exception(E::LoadPageFault) => ReturnReason::PageFault(
                    va!(stval::read()),
                    PageFaultFlags::READ | PageFaultFlags::USER,
                ),
                Trap::Exception(E::StorePageFault) => ReturnReason::PageFault(
                    va!(stval::read()),
                    PageFaultFlags::WRITE | PageFaultFlags::USER,
                ),
                Trap::Exception(E::InstructionPageFault) => ReturnReason::PageFault(
                    va!(stval::read()),
                    PageFaultFlags::EXECUTE | PageFaultFlags::USER,
                ),
                Trap::Exception(e) => {
                    ReturnReason::Exception(ExceptionInfo { e, stval: stval::read() })
                }
            })
        } else {
            Some(ReturnReason::Unknown)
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
    pub e: E,
    /// The faulting address (from `stval`).
    pub stval: usize,
}

impl ExceptionInfo {
    /// Returns a generalized kind of this exception.
    pub fn kind(&self) -> ExceptionKind {
        match self.e {
            E::Breakpoint => ExceptionKind::Breakpoint,
            E::IllegalInstruction => ExceptionKind::IllegalInstruction,
            E::InstructionMisaligned | E::LoadMisaligned | E::StoreMisaligned => {
                ExceptionKind::Misaligned
            }
            _ => ExceptionKind::Other,
        }
    }
}
