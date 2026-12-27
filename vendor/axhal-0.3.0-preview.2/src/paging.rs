//! Page table manipulation.

use axalloc::{UsageKind, global_allocator};
use memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};
use page_table_multiarch::PagingHandler;
#[cfg(target_pointer_width = "64")]
pub use page_table_multiarch::{zero_page_4k, zero_page_prefix};
#[doc(no_inline)]
pub use page_table_multiarch::{MappingFlags, PageSize, PagingError, PagingResult};

use crate::mem::{phys_to_virt, virt_to_phys};

/// Implementation of [`PagingHandler`], to provide physical memory manipulation to
/// the [page_table_multiarch] crate.
pub struct PagingHandlerImpl;

// Table pages are private to this pool until removed, never mixed with
// general or anonymous frames. CPU-local storage is initialized before paging.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[percpu::def_percpu]
static ZERO_TABLES: heapless::Vec<PhysAddr, 128> = heapless::Vec::new();

impl PagingHandler for PagingHandlerImpl {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    #[inline]
    fn take_zeroed_table() -> Option<PhysAddr> {
        let _irq = kernel_guard::IrqSave::new();
        // SAFETY: no migration, IRQs or callbacks during the pop.
        unsafe { ZERO_TABLES.current_ref_mut_raw() }.pop()
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    unsafe fn recycle_table(paddr: PhysAddr, mut dirty: u32) {
        let page: *mut u8 = phys_to_virt(paddr).as_mut_ptr();
        // Clear before publication, with interrupts in the caller's state.
        // SAFETY: the page is detached and each set bit covers 128 bytes.
        if dirty == u32::MAX {
            unsafe { zero_page_4k(page) };
        } else {
            while dirty != 0 {
                let block = dirty.trailing_zeros() as usize;
                // A dirty group is exactly sixteen aligned PTEs. Clear
                // all sixteen directly without setting up a general memset
                // (or touching the vector and interrupt state) per group.
                const _: () = assert!(u32::BITS as usize * 128 == PAGE_SIZE_4K);
                // SAFETY: 0 <= block <= 31 in this loop, and the caller
                // owns the entire detached, page-aligned table frame.
                unsafe {
                    let dst = page.add(block * 128);
                    #[cfg(target_arch = "riscv64")]
                    core::arch::asm!(
                        ".irp ofs,0,8,16,24,32,40,48,56,64,72,80,88,96,104,112,120",
                        "sd zero, \\ofs({dst})",
                        ".endr",
                        dst = in(reg) dst,
                        options(nostack),
                    );
                    #[cfg(target_arch = "loongarch64")]
                    core::arch::asm!(
                        ".irp ofs,0,8,16,24,32,40,48,56,64,72,80,88,96,104,112,120",
                        "st.d $zero, {dst}, \\ofs",
                        ".endr",
                        dst = in(reg) dst,
                        options(nostack),
                    );
                }
                dirty &= dirty - 1;
            }
        }
        debug_assert!(unsafe { core::slice::from_raw_parts(page, PAGE_SIZE_4K) }
            .iter().all(|&b| b == 0));
        let overflow = {
            let _irq = kernel_guard::IrqSave::new();
            // SAFETY: only this CPU accesses this stack with IRQs masked.
            unsafe { ZERO_TABLES.current_ref_mut_raw() }.push(paddr).is_err()
        };
        if overflow {
            Self::dealloc_frame(paddr);
        }
    }

    fn alloc_frame() -> Option<PhysAddr> {
        Self::alloc_frames(1, PAGE_SIZE_4K)
    }

    fn alloc_frames(num: usize, align: usize) -> Option<PhysAddr> {
        global_allocator()
            .alloc_pages(num, align, UsageKind::PageTable)
            .map(|vaddr| virt_to_phys(vaddr.into()))
            .ok()
    }

    fn dealloc_frame(paddr: PhysAddr) {
        Self::dealloc_frames(paddr, 1)
    }

    fn dealloc_frames(paddr: PhysAddr, num: usize) {
        global_allocator().dealloc_pages(phys_to_virt(paddr).as_usize(), num, UsageKind::PageTable);
    }

    #[inline]
    fn phys_to_virt(paddr: PhysAddr) -> VirtAddr {
        phys_to_virt(paddr)
    }
}

cfg_if::cfg_if! {
    if #[cfg(target_arch = "x86_64")] {
        /// The architecture-specific page table.
        pub type PageTable = page_table_multiarch::x86_64::X64PageTable<PagingHandlerImpl>;
        /// The architecture-specific page table cursor.
        pub type PageTableCursor<'a> = page_table_multiarch::x86_64::X64PageTableCursor<'a, PagingHandlerImpl>;
    } else if #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))] {
        /// The architecture-specific page table.
        pub type PageTable = page_table_multiarch::riscv::Sv39PageTable<PagingHandlerImpl>;
        /// The architecture-specific page table cursor.
        pub type PageTableCursor<'a> = page_table_multiarch::riscv::Sv39PageTableCursor<'a, PagingHandlerImpl>;
    } else if #[cfg(target_arch = "aarch64")]{
        /// The architecture-specific page table.
        pub type PageTable = page_table_multiarch::aarch64::A64PageTable<PagingHandlerImpl>;
        /// The architecture-specific page table cursor.
        pub type PageTableCursor<'a> = page_table_multiarch::aarch64::A64PageTableCursor<'a, PagingHandlerImpl>;
    } else if #[cfg(target_arch = "loongarch64")] {
        /// The architecture-specific page table.
        pub type PageTable = page_table_multiarch::loongarch64::LA64PageTable<PagingHandlerImpl>;
        /// The architecture-specific page table cursor.
        pub type PageTableCursor<'a> = page_table_multiarch::loongarch64::LA64PageTableCursor<'a, PagingHandlerImpl>;
    }
}
