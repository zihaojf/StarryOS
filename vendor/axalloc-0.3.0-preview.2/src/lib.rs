//! [ArceOS](https://github.com/arceos-org/arceos) global memory allocator.
//!
//! It provides [`GlobalAllocator`], which implements the trait
//! [`core::alloc::GlobalAlloc`]. A static global variable of type
//! [`GlobalAllocator`] is defined with the `#[global_allocator]` attribute, to
//! be registered as the standard library's default allocator.

#![no_std]

#[macro_use]
extern crate log;
extern crate alloc;

use core::fmt;

use strum::{IntoStaticStr, VariantArray};

const PAGE_SIZE: usize = 0x1000;

mod page;
pub use page::GlobalPage;

/// Tracking of memory usage, enabled with the `tracking` feature.
#[cfg(feature = "tracking")]
pub mod tracking;

#[cfg(feature = "profile")]
pub mod profile {
    use core::sync::atomic::{AtomicU64, Ordering};

    use crate::UsageKind;

    pub(crate) static POOL_OVERFLOW_DRAINS: AtomicU64 = AtomicU64::new(0);

    pub fn pool_overflow_drains() -> u64 {
        POOL_OVERFLOW_DRAINS.load(Ordering::Relaxed)
    }

    static FRAME_ALLOC: AtomicU64 = AtomicU64::new(0);
    static FRAME_DEALLOC: AtomicU64 = AtomicU64::new(0);

    #[inline(always)]
    pub(crate) fn record_alloc(kind: UsageKind, num_pages: usize) {
        if matches!(kind, UsageKind::VirtMem | UsageKind::PageTable) {
            FRAME_ALLOC.fetch_add(num_pages as u64, Ordering::Relaxed);
        }
    }

    #[inline(always)]
    pub(crate) fn record_dealloc(kind: UsageKind, num_pages: usize) {
        if matches!(kind, UsageKind::VirtMem | UsageKind::PageTable) {
            FRAME_DEALLOC.fetch_add(num_pages as u64, Ordering::Relaxed);
        }
    }

    pub fn frame_alloc() -> u64 {
        FRAME_ALLOC.load(Ordering::Relaxed)
    }

    pub fn frame_dealloc() -> u64 {
        FRAME_DEALLOC.load(Ordering::Relaxed)
    }

    pub fn reset() {
        POOL_OVERFLOW_DRAINS.store(0, Ordering::Relaxed);
        FRAME_ALLOC.store(0, Ordering::Relaxed);
        FRAME_DEALLOC.store(0, Ordering::Relaxed);
    }
}

/// Kinds of memory usage for tracking.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, VariantArray, IntoStaticStr)]
pub enum UsageKind {
    /// Heap allocations made by kernel Rust code.
    RustHeap,
    /// Virtual memory, usually used for user space.
    VirtMem,
    /// Page cache for file systems.
    PageCache,
    /// Page tables.
    PageTable,
    /// DMA memory.
    Dma,
    /// Memory used by [`GlobalPage`].
    Global,
}

/// Statistics of memory usages.
#[derive(Clone, Copy)]
pub struct Usages(pub(crate) [usize; UsageKind::VARIANTS.len()]);

#[allow(dead_code)]
impl Usages {
    const fn new() -> Self {
        Self([0; UsageKind::VARIANTS.len()])
    }

    fn alloc(&mut self, kind: UsageKind, size: usize) {
        self.0[kind as usize] += size;
    }

    fn dealloc(&mut self, kind: UsageKind, size: usize) {
        self.0[kind as usize] -= size;
    }

    /// Get the memory usage for a specific kind.
    pub fn get(&self, kind: UsageKind) -> usize {
        self.0[kind as usize]
    }
}

impl fmt::Debug for Usages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("UsageStats");
        for &kind in UsageKind::VARIANTS {
            d.field(kind.into(), &self.0[kind as usize]);
        }
        d.finish()
    }
}

// Select implementation based on features
// When axvisor is enabled, use axvisor_impl (axallocator features are ignored)
#[cfg(feature = "hv")]
mod axvisor_impl;
#[cfg(feature = "hv")]
use axvisor_impl as imp;

// When axvisor is not enabled, use default_impl with axallocator
#[cfg(not(feature = "hv"))]
mod default_impl;
#[cfg(not(feature = "hv"))]
use default_impl as imp;
// Re-export AddrTranslator when using hv implementation
#[cfg(feature = "hv")]
pub use imp::AddrTranslator;
// Re-export DefaultByteAllocator from both implementations
pub use imp::DefaultByteAllocator;
// Re-export types and functions from the implementation
pub use imp::{GlobalAllocator, global_add_memory, global_init};

impl GlobalAllocator {
    /// Allocate an independently releasable run and initialize every frame
    /// before handing it to the caller, as for a single clean cache page.
    #[inline]
    pub fn alloc_zeroed_splittable_pages(&self, pages: usize, kind: UsageKind) -> Option<usize> {
        let base = self.alloc_splittable_pages(pages, kind)?;
        // SAFETY: the entire aligned run is still exclusively ours. Allocation
        // has already checked pages * PAGE_SIZE for overflow.
        #[cfg(all(target_os = "none", any(target_arch = "riscv64", target_arch = "loongarch64")))]
        for i in 0..pages {
            unsafe { page_table_multiarch::zero_page_4k((base + i * PAGE_SIZE) as *mut u8) };
        }
        #[cfg(not(all(target_os = "none", any(target_arch = "riscv64", target_arch = "loongarch64"))))]
        unsafe { core::ptr::write_bytes(base as *mut u8, 0, pages * PAGE_SIZE) };
        Some(base)
    }
}

/// Returns the reference to the global allocator.
pub fn global_allocator() -> &'static GlobalAllocator {
    imp::global_allocator()
}

/// Release the backing storage of each byte vector, leaving empty vectors.
///
/// Only the kernel's own global heap can combine these frees. Host builds
/// and tests can use a different allocator, and tracking must observe each
/// deallocation through the normal global allocator entry point.
pub fn release_byte_batch(bufs: &mut [alloc::vec::Vec<u8>]) {
    cfg_if::cfg_if! {
        if #[cfg(all(target_os = "none", not(test), not(feature = "hv"), not(feature = "tracking")))] {
            imp::release_byte_batch(bufs);
        } else {
            for buf in bufs {
                drop(core::mem::take(buf));
            }
        }
    }
}
