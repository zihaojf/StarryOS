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

/// Lightweight profiling counters for CPU-level operations.
#[cfg(feature = "profile")]
pub mod profile {
    use core::sync::atomic::{AtomicU64, Ordering};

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
