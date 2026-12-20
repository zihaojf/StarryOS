use core::arch::naked_asm;
#[cfg(feature = "fp-simd")]
use core::sync::atomic::{AtomicUsize, Ordering};
use memory_addr::VirtAddr;
use riscv::register::sstatus::{self, FS};

#[cfg(feature = "fp-simd")]
pub(super) const LAZY_FP_CLEAR_SENTINEL: usize = 1;

#[cfg(feature = "fp-simd")]
static PENDING_FP_RESTORE: AtomicUsize = AtomicUsize::new(0);

// Only used on the single CPU with tagged translations. The kernel never
// uses FP for computation, so the saved user trap status describes the
// live registers until we install a lazy restore or return to user mode.
#[cfg(feature = "fp-simd")]
static USER_FS: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(FS::Initial as u8);

#[cfg(all(feature = "fp-simd", feature = "uspace"))]
#[inline(always)]
pub(super) fn note_user_fs(fs: FS) {
    if crate::asm::local_asids_enabled() {
        USER_FS.store(fs as u8, Ordering::Relaxed);
    }
}

#[cfg(feature = "fp-simd")]
#[inline(always)]
pub(super) fn live_fs(lazy: bool) -> FS {
    if !lazy {
        return sstatus::read().fs();
    }
    match USER_FS.load(Ordering::Relaxed) {
        n if n == FS::Dirty as u8 => FS::Dirty,
        n if n == FS::Clean as u8 => FS::Clean,
        n if n == FS::Initial as u8 => FS::Initial,
        _ => FS::Off,
    }
}

#[cfg(all(feature = "fp-simd", feature = "uspace"))]
#[inline]
pub(super) fn pending_fp_restore() -> usize {
    PENDING_FP_RESTORE.load(Ordering::Relaxed)
}

#[cfg(all(feature = "fp-simd", feature = "uspace"))]
#[inline]
pub(super) fn set_pending_fp_clear() {
    PENDING_FP_RESTORE.store(LAZY_FP_CLEAR_SENTINEL, Ordering::Relaxed);
}

#[cfg(all(feature = "fp-simd", feature = "uspace"))]
#[inline]
pub(super) fn take_pending_fp_restore() -> usize {
    PENDING_FP_RESTORE.swap(0, Ordering::Relaxed)
}

/// General registers of RISC-V.
#[allow(missing_docs)]
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct GeneralRegisters {
    pub zero: usize,
    pub ra: usize,
    pub sp: usize,
    pub gp: usize,
    pub tp: usize,
    pub t0: usize,
    pub t1: usize,
    pub t2: usize,
    pub s0: usize,
    pub s1: usize,
    pub a0: usize,
    pub a1: usize,
    pub a2: usize,
    pub a3: usize,
    pub a4: usize,
    pub a5: usize,
    pub a6: usize,
    pub a7: usize,
    pub s2: usize,
    pub s3: usize,
    pub s4: usize,
    pub s5: usize,
    pub s6: usize,
    pub s7: usize,
    pub s8: usize,
    pub s9: usize,
    pub s10: usize,
    pub s11: usize,
    pub t3: usize,
    pub t4: usize,
    pub t5: usize,
    pub t6: usize,
}

/// Floating-point registers of RISC-V.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FpState {
    /// the state of the RISC-V Floating-Point Unit (FPU)
    pub fp: [u64; 32],
    /// the floating-point control and status register
    pub fcsr: usize,
    /// the floating-point status (dirty, clean, off)
    pub fs: FS,
}

impl Default for FpState {
    fn default() -> Self {
        Self {
            fs: FS::Initial,
            fp: [0; 32],
            fcsr: 0,
        }
    }
}

#[cfg(feature = "fp-simd")]
impl FpState {
    /// Restores the floating-point registers from this FP state
    #[inline]
    pub fn restore(&self) {
        unsafe { restore_fp_registers(self) }
    }

    /// Saves the current floating-point registers to this FP state
    #[inline]
    pub fn save(&mut self) {
        unsafe { save_fp_registers(self) }
    }

    /// Clears all floating-point registers to zero
    #[inline]
    pub fn clear() {
        unsafe { clear_fp_registers() }
    }

    /// Copies the running task's user FP image into a new task at fork.
    /// The caller must exclude scheduling until the snapshot is complete.
    pub unsafe fn inherit_current(&mut self) {
        let pending = PENDING_FP_RESTORE.load(Ordering::Relaxed);
        if pending == LAZY_FP_CLEAR_SENTINEL {
            self.fs = FS::Initial;
        } else if pending != 0 {
            *self = unsafe { *(pending as *const Self) };
        } else {
            match sstatus::read().fs() {
                FS::Dirty | FS::Clean => {
                    self.save();
                    self.fs = FS::Clean;
                }
                _ => self.fs = FS::Initial,
            }
        }
    }

    /// Handles floating-point state context switching
    ///
    /// Saves the current task's FP state (if needed) and restores the next task's FP state
    pub fn switch_to(&mut self, next_fp_state: &FpState) {
        self.switch_with_mode(next_fp_state, crate::asm::local_asids_enabled());
    }

    #[inline(always)]
    fn switch_with_mode(&mut self, next_fp_state: &FpState, lazy: bool) {
        let pending = if lazy { PENDING_FP_RESTORE.load(Ordering::Relaxed) } else { 0 };
        // With a pending restore the saved image is authoritative. In
        // particular, an exec followed by no FP use must discard the old one.
        let current_fs = if pending != 0 {
            if pending == LAZY_FP_CLEAR_SENTINEL {
                self.fs = FS::Initial;
            }
            FS::Off
        } else {
            let fs = live_fs(lazy);
            if fs == FS::Dirty {
                self.save();
                self.fs = FS::Clean;
            } else if fs == FS::Initial {
                self.fs = FS::Initial;
            }
            fs
        };

        if lazy {
            let next = match next_fp_state.fs {
                FS::Clean => next_fp_state as *const FpState as usize,
                FS::Initial if current_fs == FS::Initial => return,
                FS::Initial => LAZY_FP_CLEAR_SENTINEL,
                FS::Off => {
                    USER_FS.store(FS::Off as u8, Ordering::Relaxed);
                    0
                }
                FS::Dirty => unreachable!("FP state of the next task should not be dirty"),
            };
            if next != pending {
                PENDING_FP_RESTORE.store(next, Ordering::Relaxed);
            }
            if current_fs != FS::Off {
                unsafe { sstatus::set_fs(FS::Off) };
            }
            return;
        }

        if current_fs == FS::Off && next_fp_state.fs != FS::Off {
            unsafe { sstatus::set_fs(FS::Initial) };
        }
        // restore the next task's FP state
        match next_fp_state.fs {
            FS::Clean => next_fp_state.restore(), // the next task's FP state is clean, we should restore it
            FS::Initial if current_fs == FS::Initial => {}
            FS::Initial => FpState::clear(),      // restore the FP state as constant values(all 0)
            FS::Off => {}                         // do nothing
            FS::Dirty => unreachable!("FP state of the next task should not be dirty"),
        }
        unsafe { sstatus::set_fs(next_fp_state.fs) }; // set the FP state to the next task's FP state
    }
}

/// Saved registers when a trap (interrupt or exception) occurs.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TrapFrame {
    /// All general registers.
    pub regs: GeneralRegisters,
    /// Supervisor Exception Program Counter.
    pub sepc: usize,
    /// Supervisor Status Register.
    pub sstatus: sstatus::Sstatus,
}

impl Default for TrapFrame {
    fn default() -> Self {
        Self {
            regs: GeneralRegisters::default(),
            sepc: 0,
            sstatus: sstatus::Sstatus::from_bits(0),
        }
    }
}

impl TrapFrame {
    /// Gets the 0th syscall argument.
    pub const fn arg0(&self) -> usize {
        self.regs.a0
    }

    /// Sets the 0th syscall argument.
    pub const fn set_arg0(&mut self, a0: usize) {
        self.regs.a0 = a0;
    }

    /// Gets the 1st syscall argument.
    pub const fn arg1(&self) -> usize {
        self.regs.a1
    }

    /// Sets the 1th syscall argument.
    pub const fn set_arg1(&mut self, a1: usize) {
        self.regs.a1 = a1;
    }

    /// Gets the 2nd syscall argument.
    pub const fn arg2(&self) -> usize {
        self.regs.a2
    }

    /// Sets the 2nd syscall argument.
    pub const fn set_arg2(&mut self, a2: usize) {
        self.regs.a2 = a2;
    }

    /// Gets the 3rd syscall argument.
    pub const fn arg3(&self) -> usize {
        self.regs.a3
    }

    /// Sets the 3rd syscall argument.
    pub const fn set_arg3(&mut self, a3: usize) {
        self.regs.a3 = a3;
    }

    /// Gets the 4th syscall argument.
    pub const fn arg4(&self) -> usize {
        self.regs.a4
    }

    /// Sets the 4th syscall argument.
    pub const fn set_arg4(&mut self, a4: usize) {
        self.regs.a4 = a4;
    }

    /// Gets the 5th syscall argument.
    pub const fn arg5(&self) -> usize {
        self.regs.a5
    }

    /// Sets the 5th syscall argument.
    pub const fn set_arg5(&mut self, a5: usize) {
        self.regs.a5 = a5;
    }

    /// Gets the syscall number.
    pub const fn sysno(&self) -> usize {
        self.regs.a7
    }

    /// Sets the syscall number.
    pub const fn set_sysno(&mut self, a7: usize) {
        self.regs.a7 = a7;
    }

    /// Gets the instruction pointer.
    pub const fn ip(&self) -> usize {
        self.sepc
    }

    /// Sets the instruction pointer.
    pub const fn set_ip(&mut self, pc: usize) {
        self.sepc = pc;
    }

    /// Gets the stack pointer.
    pub const fn sp(&self) -> usize {
        self.regs.sp
    }

    /// Sets the stack pointer.
    pub const fn set_sp(&mut self, sp: usize) {
        self.regs.sp = sp;
    }

    /// Gets the return value register.
    pub const fn retval(&self) -> usize {
        self.regs.a0
    }

    /// Sets the return value register.
    pub const fn set_retval(&mut self, a0: usize) {
        self.regs.a0 = a0;
    }

    /// Sets the return address.
    pub const fn set_ra(&mut self, ra: usize) {
        self.regs.ra = ra;
    }

    /// Gets the TLS area.
    pub const fn tls(&self) -> usize {
        self.regs.tp
    }

    /// Sets the TLS area.
    pub const fn set_tls(&mut self, tls_area: usize) {
        self.regs.tp = tls_area;
    }

    /// Unwind the stack and get the backtrace.
    pub fn backtrace(&self) -> axbacktrace::Backtrace {
        axbacktrace::Backtrace::capture_trap(self.regs.s0 as _, self.sepc as _, self.regs.ra as _)
    }
}

/// Saved hardware states of a task.
///
/// The context usually includes:
///
/// - Callee-saved registers
/// - Stack pointer register
/// - Thread pointer register (for kernel-space thread-local storage)
/// - FP/SIMD registers
///
/// On context switch, current task saves its context from CPU to memory,
/// and the next task restores its context from memory to CPU.
#[allow(missing_docs)]
#[repr(C)]
#[derive(Debug, Default)]
pub struct TaskContext {
    pub ra: usize, // return address (x1)
    pub sp: usize, // stack pointer (x2)

    pub s0: usize, // x8-x9
    pub s1: usize,

    pub s2: usize, // x18-x27
    pub s3: usize,
    pub s4: usize,
    pub s5: usize,
    pub s6: usize,
    pub s7: usize,
    pub s8: usize,
    pub s9: usize,
    pub s10: usize,
    pub s11: usize,
    /// Thread Pointer
    pub tp: usize,
    /// The `satp` register value, i.e., the page table root.
    #[cfg(feature = "uspace")]
    pub satp: memory_addr::PhysAddr,
    #[cfg(feature = "fp-simd")]
    pub fp_state: FpState,
}

// Both entry points may select an ordinary task with a saved kernel stack.
macro_rules! restore_context {
    () => {
        "
        // restore new context
        LDR     s11, a1, 13
        LDR     s10, a1, 12
        LDR     s9, a1, 11
        LDR     s8, a1, 10
        LDR     s7, a1, 9
        LDR     s6, a1, 8
        LDR     s5, a1, 7
        LDR     s4, a1, 6
        LDR     s3, a1, 5
        LDR     s2, a1, 4
        LDR     s1, a1, 3
        LDR     s0, a1, 2
        LDR     sp, a1, 1
        LDR     ra, a1, 0

        ret"
    };
}

impl TaskContext {
    /// Creates a dummy context for a new task.
    ///
    /// Note the context is not initialized, it will be filled by [`switch_to`]
    /// (for initial tasks) and [`init`] (for regular tasks) methods.
    ///
    /// [`init`]: TaskContext::init
    /// [`switch_to`]: TaskContext::switch_to
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "uspace")]
            satp: crate::asm::read_kernel_page_table(),
            ..Default::default()
        }
    }

    /// Initializes the context for a new task, with the given entry point and
    /// kernel stack.
    pub fn init(&mut self, entry: usize, kstack_top: VirtAddr, tls_area: VirtAddr) {
        self.sp = kstack_top.as_usize();
        self.ra = entry;
        self.tp = tls_area.as_usize();
    }

    /// Changes the page table root in this context.
    ///
    /// The hardware register for page table root (`satp` for riscv64) will be
    /// updated to the next task's after [`Self::switch_to`].
    #[cfg(feature = "uspace")]
    pub fn set_page_table_root(&mut self, satp: memory_addr::PhysAddr) {
        self.satp = satp;
    }

    /// Switches to another task.
    ///
    /// It first saves the current task's context from CPU to this place, and then
    /// restores the next task's context from `next_ctx` to CPU.
    #[unsafe(link_section = ".text.switch.core.switch")]
    pub fn switch_to(&mut self, next_ctx: &Self) {
        self.activate(next_ctx);
        unsafe { context_switch(self, next_ctx) }
    }

    /// Lend the running root to the per-CPU idle thread, or depart from
    /// idle using the actual hardware root rather than its saved default.
    ///
    /// # Safety
    /// Uniprocessor only, with IRQs and preemption masked. On entry, the
    /// sleeping task must pin its address space until idle switches out.
    /// Idle must not access user addresses, and must always use this exit
    /// path before another task runs. TLS and FP still switch normally.
    #[inline]
    pub unsafe fn switch_idle<const ENTER: bool>(&mut self, next_ctx: &Self) {
        self.activate_inner::<true, ENTER>(next_ctx);
        unsafe { context_switch(self, next_ctx) }
    }

    #[inline]
    fn activate(&mut self, next_ctx: &Self) {
        self.activate_inner::<false, false>(next_ctx);
    }

    #[inline(always)]
    fn activate_inner<const IDLE: bool, const ENTER: bool>(&mut self, next_ctx: &Self) {
        #[cfg(feature = "tls")]
        {
            self.tp = crate::asm::read_thread_pointer();
            unsafe { crate::asm::write_thread_pointer(next_ctx.tp) };
        }
        // Both tagged translation and lazy FP depend on the same UP mode.
        #[cfg(any(feature = "uspace", feature = "fp-simd"))]
        let tagged = crate::asm::local_asids_enabled();
        #[cfg(feature = "uspace")]
        if !(IDLE && ENTER)
            && (if IDLE { crate::asm::read_user_page_table() } else { self.satp }) != next_ctx.satp
        {
            #[cfg(feature = "profile")]
            crate::profile::inc_ctx_root_change();
            unsafe { crate::asm::switch_user_root(next_ctx.satp, tagged) };
            if !tagged { crate::asm::flush_tlb(None); }
        }
        #[cfg(feature = "fp-simd")]
        {
            self.fp_state.switch_with_mode(&next_ctx.fp_state, tagged);
        }

    }

    #[cfg(target_arch = "riscv64")]
    /// Install a user-return continuation instead of saving a kernel call chain.
    ///
    /// # Safety
    /// The caller must be the active driver callback with interrupts masked.
    /// Both contexts must stay pinned and the next context must be returned
    /// to the driver immediately. The anchor belongs to this task only.
    #[inline]
    pub unsafe fn suspend_user(&mut self, next_ctx: &Self, sp: usize, resume: usize) {
        self.sp = sp;
        self.ra = resume;
        self.activate(next_ctx);
    }

    #[cfg(target_arch = "riscv64")]
    /// Run a user loop with a stable return point on its own kernel stack.
    ///
    /// # Safety
    /// The callback owns data for this call. Return null on exit or a pinned,
    /// activated context after suspend_user. No Rust frame may be abandoned.
    #[unsafe(naked)]
    #[unsafe(link_section = ".text.switch.core.driver")]
    pub unsafe extern "C" fn drive_user(
        _data: *mut (),
        _turn: unsafe extern "C" fn(*mut (), usize, usize) -> *const Self,
    ) {
        naked_asm!(
            include_asm_macros!(),
            // Save the enclosing task_entry/FnOnce ABI frame once, not on
            // each park. Only the anchor and resume PC survive a user park.
            "
            addi sp, sp, -128
            sd a0, 0(sp)
            sd a1, 8(sp)
            sd ra, 120(sp)
            sd s0, 16(sp)
            sd s1, 24(sp)
            sd s2, 32(sp)
            sd s3, 40(sp)
            sd s4, 48(sp)
            sd s5, 56(sp)
            sd s6, 64(sp)
            sd s7, 72(sp)
            sd s8, 80(sp)
            sd s9, 88(sp)
            sd s10, 96(sp)
            sd s11, 104(sp)

        2:
            ld s0, 16(sp)
            ld a0, 0(sp)
            mv a1, sp
            lla a2, 2b
            ld t0, 8(sp)
            jalr t0
            beqz a0, 3f
            mv a1, a0
            ld ra, 0(a1)
            lla t0, 2b
            bne ra, t0, 4f
            ld sp, 8(a1)
            j 2b
        3:
            ld s0, 16(sp)
            ld s1, 24(sp)
            ld s2, 32(sp)
            ld s3, 40(sp)
            ld s4, 48(sp)
            ld s5, 56(sp)
            ld s6, 64(sp)
            ld s7, 72(sp)
            ld s8, 80(sp)
            ld s9, 88(sp)
            ld s10, 96(sp)
            ld s11, 104(sp)
            ld ra, 120(sp)
            addi sp, sp, 128
            ret
        4:
            ",
            restore_context!(),
        );
    }
}

#[cfg(feature = "fp-simd")]
#[unsafe(naked)]
unsafe extern "C" fn save_fp_registers(fp_state: &mut FpState) {
    naked_asm!(
        include_fp_asm_macros!(),
        "
        PUSH_FLOAT_REGS a0
        frcsr t0
        STR t0, a0, 32
        ret"
    )
}

#[cfg(feature = "fp-simd")]
#[unsafe(naked)]
unsafe extern "C" fn restore_fp_registers(fp_state: &FpState) {
    naked_asm!(
        include_fp_asm_macros!(),
        "
        POP_FLOAT_REGS a0
        LDR t0, a0, 32
        fscsr x0, t0
        ret"
    )
}

#[cfg(feature = "fp-simd")]
#[unsafe(naked)]
unsafe extern "C" fn clear_fp_registers() {
    naked_asm!(
        include_fp_asm_macros!(),
        "
        CLEAR_FLOAT_REGS
        fscsr zero
        ret"
    )
}

#[unsafe(naked)]
#[unsafe(link_section = ".text.switch.core.swap")]
unsafe extern "C" fn context_switch(_current_task: &mut TaskContext, _next_task: &TaskContext) {
    naked_asm!(
        include_asm_macros!(),
        "
        // save old context (callee-saved registers)
        STR     ra, a0, 0
        STR     sp, a0, 1
        STR     s0, a0, 2
        STR     s1, a0, 3
        STR     s2, a0, 4
        STR     s3, a0, 5
        STR     s4, a0, 6
        STR     s5, a0, 7
        STR     s6, a0, 8
        STR     s7, a0, 9
        STR     s8, a0, 10
        STR     s9, a0, 11
        STR     s10, a0, 12
        STR     s11, a0, 13

        ",
        restore_context!(),
    )
}
