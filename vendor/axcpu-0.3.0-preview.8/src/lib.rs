#![cfg_attr(not(test), no_std)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![deny(missing_docs)]
#![doc = include_str!("../README.md")]

#[macro_use]
extern crate log;

#[macro_use]
extern crate memory_addr;

#[macro_use]
pub mod trap;

#[cfg(feature = "uspace")]
mod uspace_common;

/// One 64-byte slot for the 8-way direct-mapped (`region & 7`) anonymous
/// store page-fault fast cache.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AnonLeafSlot {
    /// Page-aligned inclusive start of the cached private anon RW 4K VMA.
    pub vma_start: usize,
    /// Page-aligned exclusive end of the cached private anon RW 4K VMA.
    pub vma_end: usize,
    /// Cached 2 MiB region (`va >> 21`), or `usize::MAX` if empty.
    pub region: usize,
    /// Direct-mapped kernel VA of the 4 KiB leaf page table (512 x 8-byte PTEs).
    pub leaf_ptr: usize,
    /// Pointer to `TableFrame.dirty: u32`, or 0 if `owned_tables` is `None`.
    pub dirty_ptr: usize,
    /// Precomputed hardware leaf PTE attribute bits for `pa = 0`.
    pub pte_flags: usize,
    /// LoongArch only: another checked interval sharing this leaf and flags.
    pub alt_start: usize,
    /// Exclusive end, or zero when the second interval is empty.
    pub alt_end: usize,
}

impl AnonLeafSlot {
    const EMPTY: Self = Self {
        vma_start: 0,
        vma_end: 0,
        region: usize::MAX,
        leaf_ptr: 0,
        dirty_ptr: 0,
        pte_flags: 0,
        alt_start: 0,
        alt_end: 0,
    };
}

/// Shared ABI state for single-CPU in-assembly anonymous store page-fault fast path.
#[repr(C)]
pub struct AnonFaultFast {
    /// Non-zero iff armed and safe to consume on the current CPU.
    pub valid: usize,
    /// Expected hardware page-table root (`satp` on RV64, `PGDL` on LA64).
    pub pt_root: usize,
    /// Pointer to the pre-zeroed 4 KiB physical frame address stack.
    pub ring_ptr: usize,
    /// Current number of pre-zeroed frames available in the stack.
    pub ring_len: usize,
    /// Eight 64-byte leaf slots indexed by `(va >> 21) & 7`.
    pub slots: [AnonLeafSlot; 8],
}

/// Global single-CPU state read by `trap.S` on user store page faults.
#[unsafe(no_mangle)]
pub static mut AXCPU_ANON_FAULT_FAST: AnonFaultFast = AnonFaultFast {
    valid: 0,
    pt_root: 0,
    ring_ptr: 0,
    ring_len: 0,
    slots: [AnonLeafSlot::EMPTY; 8],
};

/// Shared ABI state for single-CPU in-assembly `rt_sigprocmask` fast path.
#[repr(C)]
pub struct SigmaskFast {
    /// Non-zero iff armed for the currently executing thread.
    pub valid: usize,
    /// Pointer to `ThreadSignalManager::blocked: AtomicU64`.
    pub blocked_ptr: usize,
    /// Pointer to `ThreadSignalManager::has_pending_local: AtomicBool`.
    pub pending_ptr: usize,
    /// Pointer to the process-wide pending signal hint, kept alive by the thread.
    pub process_pending_ptr: usize,
}

/// Global single-CPU state read by `trap.S` on `rt_sigprocmask` (135).
#[unsafe(no_mangle)]
pub static mut AXCPU_SIGMASK_FAST: SigmaskFast = SigmaskFast {
    valid: 0,
    blocked_ptr: 0,
    pending_ptr: 0,
    process_pending_ptr: 0,
};

/// Disarm the in-assembly anonymous store page-fault fast path.
#[inline(always)]
pub fn anon_fault_disarm() {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    unsafe {
        core::ptr::write_volatile(&raw mut AXCPU_ANON_FAULT_FAST.valid, 0);
    }
}

/// Lightweight profiling counters for CPU-level operations.
#[cfg(feature = "profile")]
pub mod profile {
    use core::sync::atomic::{AtomicU64, Ordering};

    // Updated by the single-CPU, non-interruptible LA refill handler.
    #[cfg(target_arch = "loongarch64")]
    #[unsafe(no_mangle)]
    static AXCPU_LA_REFILLS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

    /// LA large fills with and without a conflict scan, then small fallbacks.
    pub fn la_refills() -> (u64, u64, u64) {
        #[cfg(target_arch = "loongarch64")]
        {
            let [hits, probes, small] = [0, 1, 2].map(|i| AXCPU_LA_REFILLS[i].load(Ordering::Relaxed));
            (hits, probes, small)
        }
        #[cfg(not(target_arch = "loongarch64"))]
        { (0, 0, 0) }
    }

    /// LA promotion failures: misaligned first frame, discontinuous frames,
    /// mismatched attributes at the expected PA, or a nonempty unmergeable sibling.
    pub fn la_refill_rejects() -> [u64; 4] {
        #[cfg(target_arch = "loongarch64")]
        { [3, 4, 5, 6].map(|i| AXCPU_LA_REFILLS[i].load(Ordering::Relaxed)) }
        #[cfg(not(target_arch = "loongarch64"))]
        { [0; 4] }
    }

    /// Verified PMD hits, cache fills and discrepancies with a full walk.
    pub fn la_walk_cache() -> [u64; 3] {
        #[cfg(target_arch = "loongarch64")]
        { [7, 8, 9].map(|i| AXCPU_LA_REFILLS[i].load(Ordering::Relaxed)) }
        #[cfg(not(target_arch = "loongarch64"))]
        { [0; 3] }
    }

    static CTX_ROOT_CHANGES: AtomicU64 = AtomicU64::new(0);

    #[inline(always)]
    pub(crate) fn inc_ctx_root_change() {
        CTX_ROOT_CHANGES.fetch_add(1, Ordering::Relaxed);
    }

    /// Context switches installing a different address space on RV or LA.
    pub fn ctx_root_changes() -> u64 {
        CTX_ROOT_CHANGES.load(Ordering::Relaxed)
    }

    static TLB_FLUSH_ALL: AtomicU64 = AtomicU64::new(0);
    static TLB_FLUSH_ASID: AtomicU64 = AtomicU64::new(0);
    static TLB_FLUSH_PAGE: AtomicU64 = AtomicU64::new(0);

    #[inline(always)]
    pub(crate) fn inc_tlb_flush_all() {
        TLB_FLUSH_ALL.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn inc_tlb_flush_page() {
        TLB_FLUSH_PAGE.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn inc_tlb_flush_asid() {
        TLB_FLUSH_ASID.fetch_add(1, Ordering::Relaxed);
    }

    /// Invalidations of all addresses for a single ASID.
    pub fn tlb_flush_asid() -> u64 {
        TLB_FLUSH_ASID.load(Ordering::Relaxed)
    }

    /// Invalidations of all addresses across all ASIDs.
    pub fn tlb_flush_all() -> u64 {
        TLB_FLUSH_ALL.load(Ordering::Relaxed)
    }

    /// Returns the number of single-page TLB flushes recorded in `axcpu`.
    pub fn tlb_flush_page() -> u64 {
        TLB_FLUSH_PAGE.load(Ordering::Relaxed)
    }

    /// Resets `axcpu` profiling counters.
    pub fn reset() {
        #[cfg(target_arch = "loongarch64")]
        for count in &AXCPU_LA_REFILLS {
            count.store(0, Ordering::Relaxed);
        }
        CTX_ROOT_CHANGES.store(0, Ordering::Relaxed);
        TLB_FLUSH_ASID.store(0, Ordering::Relaxed);
        TLB_FLUSH_ALL.store(0, Ordering::Relaxed);
        TLB_FLUSH_PAGE.store(0, Ordering::Relaxed);
    }
}

cfg_if::cfg_if! {
    if #[cfg(target_arch = "x86_64")] {
        mod x86_64;
        pub use self::x86_64::*;
    } else if #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))] {
        mod riscv;
        pub use self::riscv::*;
    } else if #[cfg(target_arch = "aarch64")]{
        mod aarch64;
        pub use self::aarch64::*;
    } else if #[cfg(any(target_arch = "loongarch64"))] {
        mod loongarch64;
        pub use self::loongarch64::*;
    }
}
