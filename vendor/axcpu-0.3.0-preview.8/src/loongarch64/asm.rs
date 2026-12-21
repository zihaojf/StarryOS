//! Wrapper functions for assembly instructions.

use core::arch::asm;

use loongArch64::register::{crmd, ecfg, eentry, pgdh, pgdl};
use memory_addr::{PhysAddr, VirtAddr};
use page_table_multiarch::local_asid;

/// Enable ASID-tagged context switches on supported single-core platforms.
///
/// # Safety
/// Call only during initialization of a system configured for a single CPU.
pub unsafe fn enable_local_asids() {
    let bits = loongArch64::register::asid::read().asid_width().min(10);
    if bits != 0 {
        flush_tlb(None);
        unsafe { local_asid::enable((1 << bits) - 1) };
    }
}

/// Whether installing a user root already handles tag invalidation.
#[inline]
pub fn local_asids_enabled() -> bool {
    local_asid::enabled()
}

// Probe with invalid, non-global pairs before any user address space runs.
// Use the real TLB search result rather than assuming an STLB index layout.
// Preserve the caller's TLB management CSRs and remove both probe entries.
unsafe fn indexed_base_tlb() -> bool {
    let cfg: usize;
    let ps: usize;
    let asid: usize;
    unsafe {
        asm!("csrrd {}, 0x23", "csrrd {}, 0x1e", "csrrd {}, 0x18",
             out(reg) cfg, out(reg) ps, out(reg) asid, options(nostack));
    }
    if cfg != 0x8073f2 || ps != 12 || asid & 1023 != 0 { return false; }
    let stlb: usize;
    let mtlb: usize;
    unsafe {
        asm!(
            "csrwr {index}, 0x10",
            "csrwr {hi}, 0x11",
            "csrwr {even}, 0x12",
            "csrwr {odd}, 0x13",
            "tlbfill",
            "tlbsrch",
            "csrrd {stlb}, 0x10",
            "invtlb 0x05, $r0, {first}",
            "move {temp}, {second}",
            "csrwr {temp}, 0x11",
            "move {temp}, {want}",
            "csrwr {temp}, 0x10",
            "tlbwr",
            "tlbsrch",
            "csrrd {mtlb}, 0x10",
            "invtlb 0x05, $r0, {second}",
            "csrwr {odd}, 0x13",
            "csrwr {even}, 0x12",
            "csrwr {hi}, 0x11",
            "csrwr {index}, 0x10",
            index = inout(reg) 12usize << 24 => _,
            hi = inout(reg) 8192usize => _,
            even = inout(reg) 0usize => _,
            odd = inout(reg) 0usize => _,
            first = in(reg) 8192usize, second = in(reg) 16384usize,
            want = in(reg) (12usize << 24) | 2048,
            temp = out(reg) _, stlb = out(reg) stlb, mtlb = out(reg) mtlb,
            options(nostack),
        );
    }
    stlb & 0x8000_f8ff == 1 && mtlb & 0x8000_ffff == 2048
}

/// Install the coalescing refill handler on a single CPU with spare scratch CSRs.
///
/// # Safety
/// The caller must supply the kernel's physical address translation and own KS2..KS5.
pub unsafe fn enable_large_refill(to_phys: impl Fn(VirtAddr) -> PhysAddr) {
    use loongArch64::register::{prcfg1, prcfg2, tlbrentry};
    const LARGE_SIZES: usize = 1 << 14;
    if (cfg!(feature = "la-walk-cache") && !local_asid::enabled())
        || prcfg1::read().save_num() < 6
        || prcfg2::read().psval() & LARGE_SIZES != LARGE_SIZES
    {
        return;
    }
    unsafe extern "C" {
        fn handle_tlb_refill();
        fn handle_large_tlb_refill();
    }
    let current: usize;
    unsafe { asm!("csrrd {}, 0x88", out(reg) current) };
    if current == to_phys(VirtAddr::from(handle_tlb_refill as *const () as usize)).as_usize() {
        let was_enabled = irqs_enabled();
        disable_irqs();
        if local_asid::enabled() && unsafe { indexed_base_tlb() } {
            unsafe { local_asid::enable_base_slots() };
        }
        if was_enabled { enable_irqs(); }
        let handler = VirtAddr::from(handle_large_tlb_refill as *const () as usize);
        tlbrentry::set_tlbrentry(to_phys(handler).as_usize());
    }
}

/// Allows the current CPU to respond to interrupts.
#[inline]
pub fn enable_irqs() {
    crmd::set_ie(true)
}

/// Makes the current CPU to ignore interrupts.
#[inline]
pub fn disable_irqs() {
    crmd::set_ie(false)
}

/// Returns whether the current CPU is allowed to respond to interrupts.
#[inline]
pub fn irqs_enabled() -> bool {
    crmd::read().ie()
}

/// Relaxes the current CPU and waits for interrupts.
///
/// It must be called with interrupts enabled, otherwise it will never return.
#[inline]
pub fn wait_for_irqs() {
    unsafe { loongArch64::asm::idle() }
}

unsafe extern "C" {
    /// Wait once with no gap between enabling interrupts and IDLE.
    ///
    /// # Safety
    /// Enter with IRQs masked, no live scheduler borrow and no locks
    /// needed by IRQ handlers. IRQs are masked again on return.
    pub fn loongarch_idle_once();
}

/// Halt the current CPU.
#[inline]
pub fn halt() {
    disable_irqs();
    unsafe { loongArch64::asm::idle() }
}

/// Reads the current page table root register for user space (`PGDL`).
///
/// Returns the physical address of the page table root.
#[inline]
pub fn read_user_page_table() -> PhysAddr {
    PhysAddr::from(pgdl::read().base())
}

/// Reads the current page table root register for kernel space (`PGDH`).
///
/// Returns the physical address of the page table root.
#[inline]
pub fn read_kernel_page_table() -> PhysAddr {
    PhysAddr::from(pgdh::read().base())
}

/// Writes the register to update the current page table root for user space
/// (`PGDL`).
///
/// Note that the TLB is **NOT** flushed after this operation.
///
/// # Safety
///
/// This function is unsafe as it changes the virtual memory address space.
#[inline]
pub unsafe fn write_user_page_table(root_paddr: PhysAddr) {
    unsafe { switch_user_root(root_paddr) };
}

// Return the mode used for this installation, so the switch need not
// re-read ASID enablement when deciding whether to flush the entire TLB.
#[inline]
pub(crate) unsafe fn switch_user_root(root_paddr: PhysAddr) -> bool {
    let root = root_paddr.as_usize();
    debug_assert_eq!(root & 0xfff, 0);
    let tagged = local_asid::enabled();
    if tagged {
        let (tag, replace) = unsafe { local_asid::claim(root_paddr) };
        if replace {
            #[cfg(feature = "profile")]
            crate::profile::inc_tlb_flush_asid();
            unsafe {
                asm!("dbar 0; invtlb 0x04, {tag}, $r0", tag = in(reg) tag);
            }
        }
        // Only ASID[9:0] is ours. Preserve ASIDBITS and reserved bits.
        // PGDL is a full-width aligned write. Neither needs a CSR read.
        unsafe {
            asm!(
                // No compiler-generated memory access between the tag and
                // its root. The scheduler excludes IRQs throughout activation.
                "csrxchg {tag}, {mask}, 0x18",
                "csrwr {root}, 0x19",
                root = inout(reg) root => _,
                tag = inout(reg) tag => _,
                mask = in(reg) 0x3ffusize,
                options(nostack),
            );
        }
    } else {
        unsafe { asm!("csrwr {root}, 0x19", root = inout(reg) root => _, options(nostack)) };
    }
    tagged
}

/// Writes the register to update the current page table root for kernel space
/// (`PGDH`).
///
/// Note that the TLB is **NOT** flushed after this operation.
///
/// # Safety
///
/// This function is unsafe as it changes the virtual memory address space.
pub unsafe fn write_kernel_page_table(root_paddr: PhysAddr) {
    pgdh::set_base(root_paddr.as_usize());
}

/// Flushes the TLB.
///
/// If `vaddr` is [`None`], flushes the entire TLB. Otherwise, flushes the TLB
/// entry for the current address space. Changes to noncurrent user page
/// tables must go through the root-aware page-table cursor.
#[inline]
pub fn flush_tlb(vaddr: Option<VirtAddr>) {
    unsafe {
        let tagged = local_asid::enabled();
        if let Some(vaddr) = vaddr.filter(|va| !tagged || va.as_usize() < (1usize << 47)) {
            #[cfg(feature = "profile")]
            crate::profile::inc_tlb_flush_page();
            // <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#_dbar>
            //
            // Only after all previous load/store access operations are completely
            // executed, the DBAR 0 instruction can be executed; and only after the
            // execution of DBAR 0 is completed, all subsequent load/store access
            // operations can be executed.
            //
            // <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#_invtlb>
            //
            // formats: invtlb op, asid, addr
            //
            // Invalidate the matching global entry or current ASID pair.
            // Shared kernel VAs can be cached under multiple non-global
            // tags and still require a full flush when tagging is enabled.
            let tag = if tagged {
                loongArch64::register::asid::read().asid()
            } else {
                0
            };
            asm!("dbar 0; invtlb 0x06, {tag}, {va}", tag = in(reg) tag, va = in(reg) vaddr.as_usize());
        } else {
            #[cfg(feature = "profile")]
            crate::profile::inc_tlb_flush_all();
            // op 0x0: Clear all page table entries
            asm!("dbar 0; invtlb 0x00, $r0, $r0");
        }
    }
}

/// Writes the Exception Entry Base Address register (`EENTRY`).
///
/// It also set the Exception Configuration register (`ECFG`) to `VS=0`.
///
/// - ECFG: <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#exception-configuration>
/// - EENTRY: <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#exception-entry-base-address>
///
/// # Safety
///
/// This function is unsafe as it changes the exception handling behavior of the
/// current CPU.
#[inline]
pub unsafe fn write_exception_entry_base(eentry: usize) {
    ecfg::set_vs(0);
    eentry::set_eentry(eentry);
}

/// Writes the Page Walk Controller registers (`PWCL` and `PWCH`).
///
/// # Safety
///
/// This function is unsafe as it changes the page walk configuration such as
/// levels and starting bits.
///
/// - `PWCL`: <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#page-walk-controller-for-lower-half-address-space>
/// - `PWCH`: <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#page-walk-controller-for-higher-half-address-space>
#[inline]
pub unsafe fn write_pwc(pwcl: u32, pwch: u32) {
    unsafe {
        asm!(
            include_asm_macros!(),
            "csrwr {}, LA_CSR_PWCL",
            "csrwr {}, LA_CSR_PWCH",
            in(reg) pwcl,
            in(reg) pwch
        )
    }
}

/// Reads the thread pointer of the current CPU (`$tp`).
///
/// It is used to implement TLS (Thread Local Storage).
#[inline]
pub fn read_thread_pointer() -> usize {
    let tp;
    unsafe { asm!("move {}, $tp", out(reg) tp) };
    tp
}

/// Writes the thread pointer of the current CPU (`$tp`).
///
/// It is used to implement TLS (Thread Local Storage).
///
/// # Safety
///
/// This function is unsafe as it changes the CPU states.
#[inline]
pub unsafe fn write_thread_pointer(tp: usize) {
    unsafe { asm!("move $tp, {}", in(reg) tp) }
}

/// Enables floating-point instructions by setting `EUEN.FPE`.
///
/// - `EUEN`: <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#extended-component-unit-enable>
#[inline]
pub fn enable_fp() {
    loongArch64::register::euen::set_fpe(true);
}

/// Enables LSX extension by setting `EUEN.LSX`.
///
/// - `EUEN`: <https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#extended-component-unit-enable>
pub fn enable_lsx() {
    loongArch64::register::euen::set_sxe(true);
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
