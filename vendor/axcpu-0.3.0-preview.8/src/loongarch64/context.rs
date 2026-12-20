use core::arch::naked_asm;
#[cfg(feature = "fp-simd")]
use core::mem::offset_of;
use memory_addr::VirtAddr;

/// General registers of Loongarch64.
#[allow(missing_docs)]
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct GeneralRegisters {
    pub zero: usize,
    pub ra: usize,
    pub tp: usize,
    pub sp: usize,
    pub a0: usize,
    pub a1: usize,
    pub a2: usize,
    pub a3: usize,
    pub a4: usize,
    pub a5: usize,
    pub a6: usize,
    pub a7: usize,
    pub t0: usize,
    pub t1: usize,
    pub t2: usize,
    pub t3: usize,
    pub t4: usize,
    pub t5: usize,
    pub t6: usize,
    pub t7: usize,
    pub t8: usize,
    pub u0: usize,
    pub fp: usize,
    pub s0: usize,
    pub s1: usize,
    pub s2: usize,
    pub s3: usize,
    pub s4: usize,
    pub s5: usize,
    pub s6: usize,
    pub s7: usize,
    pub s8: usize,
}

/// Floating-point registers of LoongArch64
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct FpuState {
    /// Floating-point registers (f0-f31)
    pub fp: [u64; 32],
    /// Floating-point Condition Code register
    pub fcc: [u8; 8],
    /// Floating-point Control and Status register
    pub fcsr: u32,
    /// Upper halves of LSX registers on LSX-capable CPUs.
    pub lsx_upper: [u64; 32],
}

#[cfg(feature = "fp-simd")]
impl FpuState {
    /// Save the current FPU states from CPU to this structure.
    #[inline]
    pub fn save(&mut self) {
        unsafe { save_fp_registers(self) }
    }

    /// Restore FPU states from this structure to CPU.
    #[inline]
    pub fn restore(&self) {
        unsafe { restore_fp_registers(self) }
    }
}

/// Saved registers when a trap (interrupt or exception) occurs.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct TrapFrame {
    /// All general registers.
    pub regs: GeneralRegisters,
    /// Pre-exception Mode Information
    pub prmd: usize,
    /// Exception Return Address
    pub era: usize,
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

    /// Sets the 1st syscall argument.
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

    /// Get the syscall number.
    pub const fn sysno(&self) -> usize {
        self.regs.a7
    }

    /// Sets the syscall number.
    pub const fn set_sysno(&mut self, a7: usize) {
        self.regs.a7 = a7;
    }

    /// Gets the instruction pointer.
    pub const fn ip(&self) -> usize {
        self.era
    }

    /// Sets the instruction pointer.
    pub const fn set_ip(&mut self, pc: usize) {
        self.era = pc;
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
        axbacktrace::Backtrace::capture_trap(self.regs.fp as _, self.era as _, self.regs.ra as _)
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
    /// Return Address
    pub ra: usize,
    /// Stack Pointer
    pub sp: usize,
    /// loongArch need to save 10 static registers from $r22 to $r31
    pub s: [usize; 10],
    /// Thread Pointer
    pub tp: usize,
    #[cfg(feature = "uspace")]
    /// user page table root
    pub pgdl: usize,
    #[cfg(feature = "fp-simd")]
    /// Floating Point Unit states
    pub fpu: FpuState,
}

// Both entry points may select an ordinary task with a saved kernel stack.
macro_rules! restore_context {
    () => {
        "
        // restore new context
        LDD     $fp, $a1, 11
        LDD     $s8, $a1, 10
        LDD     $s7, $a1, 9
        LDD     $s6, $a1, 8
        LDD     $s5, $a1, 7
        LDD     $s4, $a1, 6
        LDD     $s3, $a1, 5
        LDD     $s2, $a1, 4
        LDD     $s1, $a1, 3
        LDD     $s0, $a1, 2
        LDD     $sp, $a1, 1
        LDD     $ra, $a1, 0

        ret"
    };
}

impl TaskContext {
    /// Creates a new default context for a new task.
    pub fn new() -> Self {
        Self::default()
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
    /// The hardware register for user page table root (`pgdl` for loongarch64)
    /// will be updated to the next task's after [`Self::switch_to`].
    #[cfg(feature = "uspace")]
    pub fn set_page_table_root(&mut self, pgdl: memory_addr::PhysAddr) {
        self.pgdl = pgdl.as_usize();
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
        #[cfg(feature = "uspace")]
        {
            if !(IDLE && ENTER)
                && (if IDLE { crate::asm::read_user_page_table().as_usize() } else { self.pgdl }) != next_ctx.pgdl
            {
                #[cfg(feature = "profile")]
                crate::profile::inc_ctx_root_change();
                let tagged = unsafe { crate::asm::switch_user_root(pa!(next_ctx.pgdl)) };
                if !tagged {
                    crate::asm::flush_tlb(None);
                }
            }
        }
        #[cfg(feature = "fp-simd")]
        {
            use loongArch64::register::euen;
            let fpe_enabled = euen::read().fpe();
            if fpe_enabled {
                self.fpu.save();
            }
            // The scheduler pins the incoming context while it is running.
            // KS1 is CPU-local; a migrated task consumes its own saved image.
            // Skip writing EUEN when FPE/SXE are already disabled to avoid a
            // QEMU TCG CSR helper exit on every non-FP context switch.
            if fpe_enabled {
                unsafe {
                    core::arch::asm!(
                        "csrwr {image}, 0x31",
                        "csrxchg $zero, {mask}, 0x2",
                        image = inout(reg) &next_ctx.fpu => _,
                        mask = in(reg) 3usize,
                        options(nostack),
                    );
                }
            } else {
                unsafe {
                    core::arch::asm!(
                        "csrwr {image}, 0x31",
                        image = inout(reg) &next_ctx.fpu => _,
                        options(nostack),
                    );
                }
            }
        }
    }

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
            addi.d $sp, $sp, -112
            st.d $a0, $sp, 0
            st.d $a1, $sp, 8
            st.d $ra, $sp, 104
            st.d $s0, $sp, 16
            st.d $s1, $sp, 24
            st.d $s2, $sp, 32
            st.d $s3, $sp, 40
            st.d $s4, $sp, 48
            st.d $s5, $sp, 56
            st.d $s6, $sp, 64
            st.d $s7, $sp, 72
            st.d $s8, $sp, 80
            st.d $fp, $sp, 88

        2:
            ld.d $fp, $sp, 88
            ld.d $a0, $sp, 0
            move $a1, $sp
            la.pcrel $a2, 2b
            ld.d $t0, $sp, 8
            jirl $ra, $t0, 0
            beqz $a0, 3f
            move $a1, $a0
            ld.d $ra, $a1, 0
            la.pcrel $t0, 2b
            bne $ra, $t0, 4f
            ld.d $sp, $a1, 8
            b 2b
        3:
            ld.d $s0, $sp, 16
            ld.d $s1, $sp, 24
            ld.d $s2, $sp, 32
            ld.d $s3, $sp, 40
            ld.d $s4, $sp, 48
            ld.d $s5, $sp, 56
            ld.d $s6, $sp, 64
            ld.d $s7, $sp, 72
            ld.d $s8, $sp, 80
            ld.d $fp, $sp, 88
            ld.d $ra, $sp, 104
            addi.d $sp, $sp, 112
            ret
        4:
            ",
            restore_context!(),
        );
    }
}

#[cfg(feature = "fp-simd")]
#[unsafe(naked)]
unsafe extern "C" fn save_fp_registers(fpu: &mut FpuState) {
    naked_asm!(
        include_fp_asm_macros!(),
        "
        SAVE_FP $a0
        li.w $t0, 2
        cpucfg $t0, $t0
        andi $t0, $t0, 0x40
        beqz $t0, 2f
        addi.d $t8, $a0, {upper}
        .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
            vpickve2gr.d $t0, $vr\\n, 1
            st.d $t0, $t8, (\\n * 8)
        .endr
        2:
        addi.d $t8, $a0, {fcc_offset}
        SAVE_FCC $t8
        addi.d $t8, $a0, {fcsr_offset}
        SAVE_FCSR $t8
        ret",
        upper = const offset_of!(FpuState, lsx_upper),
        fcc_offset = const offset_of!(FpuState, fcc),
        fcsr_offset = const offset_of!(FpuState, fcsr),
    )
}

#[cfg(feature = "fp-simd")]
#[unsafe(naked)]
#[unsafe(export_name = "axcpu_la_restore_fp")]
pub(super) unsafe extern "C" fn restore_fp_registers(fpu: &FpuState) {
    naked_asm!(
        include_fp_asm_macros!(),
        "
        RESTORE_FP $a0
        li.w $t0, 2
        cpucfg $t0, $t0
        andi $t0, $t0, 0x40
        beqz $t0, 2f
        addi.d $t8, $a0, {upper}
        .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
            ld.d $t0, $t8, (\\n * 8)
            vinsgr2vr.d $vr\\n, $t0, 1
        .endr
        2:
        addi.d $t8, $a0, {fcc_offset}
        RESTORE_FCC $t8
        addi.d $t8, $a0, {fcsr_offset}
        RESTORE_FCSR $t8
        ret",
        upper = const offset_of!(FpuState, lsx_upper),
        fcc_offset = const offset_of!(FpuState, fcc),
        fcsr_offset = const offset_of!(FpuState, fcsr),
    )
}

#[unsafe(naked)]
#[unsafe(link_section = ".text.switch.core.swap")]
unsafe extern "C" fn context_switch(_current_task: &mut TaskContext, _next_task: &TaskContext) {
    naked_asm!(
        include_asm_macros!(),
        "
        // save old context (callee-saved registers)
        STD     $ra, $a0, 0
        STD     $sp, $a0, 1
        STD     $s0, $a0, 2
        STD     $s1, $a0, 3
        STD     $s2, $a0, 4
        STD     $s3, $a0, 5
        STD     $s4, $a0, 6
        STD     $s5, $a0, 7
        STD     $s6, $a0, 8
        STD     $s7, $a0, 9
        STD     $s8, $a0, 10
        STD     $fp, $a0, 11

        ",
        restore_context!(),
    )
}
