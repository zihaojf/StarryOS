//! Wrapper functions for assembly instructions.

use core::sync::atomic::{AtomicUsize, Ordering};

use memory_addr::{PhysAddr, VirtAddr};
use riscv::asm;
use riscv::register::{satp, sstatus, stvec};

static KERNEL_PAGE_TABLE: AtomicUsize = AtomicUsize::new(0);

// A single optional CSR read, after the supervisor trap vector is live.
// Keep the two labels explicit: no dependence on compression or relaxation.
#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(
    ".pushsection .text.ax_probe_stimecmp, \"ax\"",
    ".balign 4",
    ".global ax_probe_stimecmp",
    "ax_probe_stimecmp:",
    "li a0, 0",
    ".global ax_probe_stimecmp_read",
    "ax_probe_stimecmp_read:",
    "csrr t0, 0x14d",
    "li a0, 1",
    ".global ax_probe_stimecmp_done",
    "ax_probe_stimecmp_done:",
    "ret",
    ".popsection",
);

/// Reports whether S-mode may use the supervisor timer comparator.
/// Call during platform initialization after setting up the trap vector.
#[cfg(target_arch = "riscv64")]
pub fn has_stimecmp() -> bool {
    unsafe extern "C" {
        fn ax_probe_stimecmp() -> usize;
    }
    // SAFETY: the probe only reads the CSR. Its illegal-instruction
    // fixup returns zero on machines without Sstc or firmware delegation.
    unsafe { ax_probe_stimecmp() != 0 }
}

/// Allows the current CPU to respond to interrupts.
#[inline]
pub fn enable_irqs() {
    unsafe { sstatus::set_sie() }
}

/// Makes the current CPU to ignore interrupts.
#[inline]
pub fn disable_irqs() {
    unsafe { sstatus::clear_sie() }
}

/// Probe Sv39 ASID support with the current root retained.
///
/// # Safety
/// Call only during initialization of a system configured for a single CPU.
#[cfg(target_arch = "riscv64")]
pub unsafe fn enable_local_asids() {
    let was_enabled = irqs_enabled();
    disable_irqs();
    let old = satp::read();
    unsafe {
        satp::set(old.mode(), 0xffff, old.ppn());
    }
    let mask = satp::read().asid();
    unsafe {
        satp::set(old.mode(), old.asid(), old.ppn());
    }
    flush_tlb(None);
    if mask != 0 {
        unsafe {
            page_table_multiarch::local_asid::enable(mask);
        }
    }
    if was_enabled {
        enable_irqs();
    }
}

/// Returns whether the current CPU is allowed to respond to interrupts.
#[inline]
pub fn irqs_enabled() -> bool {
    sstatus::read().sie()
}

/// Relaxes the current CPU and waits for interrupts.
///
/// WFI observes locally enabled interrupts even with SIE clear. Keeping
/// SIE clear across the final check and WFI prevents a lost wakeup.
#[inline]
pub fn wait_for_irqs() {
    riscv::asm::wfi()
}

/// Halt the current CPU.
#[inline]
pub fn halt() {
    disable_irqs();
    riscv::asm::wfi() // should never return
}

/// Reads the current page table root register for user space (`satp`).
///
/// RISC-V does not have a separate page table root register for user and
/// kernel space, so this operation is the same as [`read_kernel_page_table`].
///
/// Returns the physical address of the page table root.
#[inline]
pub fn read_user_page_table() -> PhysAddr {
    pa!(satp::read().ppn() << 12)
}

/// Returns the physical address of the kernel page table root.
///
/// Falls back to reading the current `satp` before memory management
/// records the permanent kernel root.
#[inline]
pub fn read_kernel_page_table() -> PhysAddr {
    let root = KERNEL_PAGE_TABLE.load(Ordering::Acquire);
    if root != 0 {
        pa!(root)
    } else {
        read_user_page_table()
    }
}

/// Writes the register to update the current page table root for user space
/// (`satp`).
///
/// RISC-V does not have a separate page table root register for user
/// and kernel space, so this operation is the same as [`write_kernel_page_table`].
///
/// Note that the TLB is **NOT** flushed after this operation.
///
/// # Safety
///
/// This function is unsafe as it changes the virtual memory address space.
#[inline]
pub unsafe fn write_user_page_table(root_paddr: PhysAddr) {
    unsafe { switch_user_root(root_paddr, local_asids_enabled()) };
}

#[inline]
/// Whether installing a user root already handles tag invalidation.
pub fn local_asids_enabled() -> bool {
    #[cfg(target_arch = "riscv64")]
    { page_table_multiarch::local_asid::enabled() }
    #[cfg(not(target_arch = "riscv64"))]
    { false }
}

// The caller samples the boot-time ASID mode once for the entire switch.
#[inline]
pub(crate) unsafe fn switch_user_root(root_paddr: PhysAddr, tagged: bool) {
    #[cfg(target_arch = "riscv64")]
    if tagged {
        let (tag, replace) = unsafe { page_table_multiarch::local_asid::claim(root_paddr) };
        unsafe { satp::set(satp::Mode::Sv39, tag, root_paddr.as_usize() >> 12) };
        if replace {
            #[cfg(feature = "profile")]
            crate::profile::inc_tlb_flush_asid();
            unsafe {
                core::arch::asm!("sfence.vma zero, {tag}", tag = in(reg) tag);
            }
        }
        return;
    }
    unsafe { satp::set(satp::Mode::Sv39, 0, root_paddr.as_usize() >> 12) };
}

/// Writes the register to update the current page table root for kernel space
/// (`satp`), recording the root for future kernel-only task contexts.
///
/// Note that the TLB is **NOT** flushed after this operation.
///
/// # Safety
///
/// This function is unsafe as it changes the virtual memory address space.
#[inline]
pub unsafe fn write_kernel_page_table(root_paddr: PhysAddr) {
    unsafe { write_user_page_table(root_paddr) };
    KERNEL_PAGE_TABLE.store(root_paddr.as_usize(), Ordering::Release);
}

/// Flushes the TLB.
///
/// If `vaddr` is [`None`], flushes the entire TLB. Otherwise, flushes the TLB
/// entry that maps the given virtual address.
#[inline]
pub fn flush_tlb(vaddr: Option<VirtAddr>) {
    if let Some(vaddr) = vaddr {
        #[cfg(feature = "profile")]
        crate::profile::inc_tlb_flush_page();
        unsafe { core::arch::asm!("sfence.vma {va}, zero", va = in(reg) vaddr.as_usize()); }
    } else {
        #[cfg(feature = "profile")]
        crate::profile::inc_tlb_flush_all();
        asm::sfence_vma_all();
    }
}

/// Writes the Supervisor Trap Vector Base Address register (`stvec`).
///
/// # Safety
///
/// This function is unsafe as it changes the exception handling behavior of the
/// current CPU.
#[inline]
pub unsafe fn write_trap_vector_base(stvec: usize) {
    let mut reg = stvec::read();
    reg.set_address(stvec);
    reg.set_trap_mode(stvec::TrapMode::Direct);
    unsafe { stvec::write(reg) }
}

/// Reads the thread pointer of the current CPU (`tp`).
///
/// It is used to implement TLS (Thread Local Storage).
#[inline]
pub fn read_thread_pointer() -> usize {
    let tp;
    unsafe { core::arch::asm!("mv {}, tp", out(reg) tp) };
    tp
}

/// Writes the thread pointer of the current CPU (`tp`).
///
/// It is used to implement TLS (Thread Local Storage).
///
/// # Safety
///
/// This function is unsafe as it changes the CPU states.
#[inline]
pub unsafe fn write_thread_pointer(tp: usize) {
    unsafe { core::arch::asm!("mv tp, {}", in(reg) tp) }
}

#[cfg(feature = "uspace")]
core::arch::global_asm!(include_asm_macros!(), include_str!("user_copy.S"));

#[cfg(feature = "uspace")]
unsafe extern "C" {
    /// Copies data from source to destination, where addresses may be in user
    /// space. Equivalent to memcpy.
    ///
    /// # Safety
    /// This function is unsafe because it performs raw memory operations.
    ///
    /// # Returns
    /// Returns the number of bytes not copied. This means 0 indicates success,
    /// while a value > 0 indicates failure.
    pub fn user_copy(dst: *mut u8, src: *const u8, size: usize) -> usize;
}
