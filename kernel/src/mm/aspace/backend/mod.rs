//! Memory mapping backends.
use alloc::{boxed::Box, sync::Arc};

use axalloc::{UsageKind, global_allocator};
use axerrno::{AxError, AxResult};
use axhal::{
    mem::{phys_to_virt, virt_to_phys},
    paging::{MappingFlags, PageSize, PageTable, PageTableCursor},
};
use axsync::Mutex;
use enum_dispatch::enum_dispatch;
use memory_addr::{DynPageIter, PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};
use memory_set::MappingBackend;

mod cow;
pub(super) use self::cow::init_frame_counters;
mod file;
mod linear;
mod shared;

pub(crate) use self::cow::{ElfEntryPage, ElfPages, shared_ro_file_pages};
pub use self::shared::SharedPages;
use super::AddrSpace;

fn divide_page(size: usize, page_size: PageSize) -> usize {
    assert!(page_size.is_aligned(size), "unaligned");
    size >> (page_size as usize).trailing_zeros()
}

#[inline]
unsafe fn zero_page_4k(ptr: *mut u8) {
    #[cfg(target_arch = "riscv64")]
    {
        let p = ptr as usize;
        let end = p + PAGE_SIZE_4K;
        unsafe {
            core::arch::asm!(
                "1:",
                "sd zero, 0({p})",
                "sd zero, 8({p})",
                "sd zero, 16({p})",
                "sd zero, 24({p})",
                "sd zero, 32({p})",
                "sd zero, 40({p})",
                "sd zero, 48({p})",
                "sd zero, 56({p})",
                "addi {p}, {p}, 64",
                "bltu {p}, {end}, 1b",
                p = inout(reg) p => _,
                end = in(reg) end,
                options(nostack),
            );
        }
    }
    #[cfg(target_arch = "loongarch64")]
    {
        let p = ptr as usize;
        let end = p + PAGE_SIZE_4K;
        unsafe {
            core::arch::asm!(
                "1:",
                "st.d $r0, {p}, 0",
                "st.d $r0, {p}, 8",
                "st.d $r0, {p}, 16",
                "st.d $r0, {p}, 24",
                "st.d $r0, {p}, 32",
                "st.d $r0, {p}, 40",
                "st.d $r0, {p}, 48",
                "st.d $r0, {p}, 56",
                "addi.d {p}, {p}, 64",
                "bltu {p}, {end}, 1b",
                p = inout(reg) p => _,
                end = in(reg) end,
                options(nostack),
            );
        }
    }
    #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
    unsafe {
        core::ptr::write_bytes(ptr, 0, PAGE_SIZE_4K);
    }
}

// The bitmap allocator permits returning each constituent frame independently.
#[cfg(target_arch = "loongarch64")]
#[derive(Default)]
struct FrameRun {
    next_va: usize,
    next_pa: usize,
    left: usize,
}

#[cfg(target_arch = "loongarch64")]
fn alloc_frame_block() -> Option<PhysAddr> {
    let base = global_allocator().alloc_splittable_pages(4, UsageKind::VirtMem)?;
    Some(virt_to_phys(VirtAddr::from(base)))
}

#[cfg(target_arch = "loongarch64")]
impl FrameRun {
    fn take(&mut self, va: VirtAddr, available: usize) -> Option<PhysAddr> {
        if self.left != 0 && self.next_va != va.as_usize() { *self = Self::default(); }
        if self.left == 0 {
            let pages = 4;
            if available < pages || va.as_usize() % (pages * PAGE_SIZE_4K) != 0 {
                return None;
            }
            self.next_pa = alloc_frame_block()?.as_usize();
            self.next_va = va.as_usize();
            self.left = pages;
        }
        let frame = PhysAddr::from(self.next_pa);
        self.left -= 1;
        self.next_pa += PAGE_SIZE_4K;
        self.next_va += PAGE_SIZE_4K;
        Some(frame)
    }
}

#[cfg(target_arch = "loongarch64")]
impl Drop for FrameRun {
    fn drop(&mut self) {
        for i in 0..self.left {
            dealloc_frame(PhysAddr::from(self.next_pa + i * PAGE_SIZE_4K), PageSize::Size4K);
        }
    }
}

fn alloc_frame(zeroed: bool, size: PageSize) -> AxResult<PhysAddr> {
    let page_size = size as usize;
    let num_pages = page_size / PAGE_SIZE_4K;
    let vaddr =
        VirtAddr::from(global_allocator().alloc_pages(num_pages, page_size, UsageKind::VirtMem)?);
    if zeroed {
        if page_size == PAGE_SIZE_4K {
            unsafe { zero_page_4k(vaddr.as_mut_ptr()) };
        } else {
            unsafe { core::ptr::write_bytes(vaddr.as_mut_ptr(), 0, page_size) };
        }
    }
    let paddr = virt_to_phys(vaddr);

    Ok(paddr)
}

fn dealloc_frame(frame: PhysAddr, align: PageSize) {
    let vaddr = phys_to_virt(frame);
    let page_size: usize = align.into();
    let num_pages = page_size / PAGE_SIZE_4K;
    global_allocator().dealloc_pages(vaddr.as_usize(), num_pages, UsageKind::VirtMem);
}

fn dealloc_frames_4k_batch(frames: &[PhysAddr]) {
    let mut vaddrs = [0usize; 64];
    for chunk in frames.chunks(vaddrs.len()) {
        for (dst, &frame) in vaddrs.iter_mut().zip(chunk.iter()) {
            *dst = phys_to_virt(frame).as_usize();
        }
        global_allocator().dealloc_pages_4k_batch(&vaddrs[..chunk.len()], UsageKind::VirtMem);
    }
}

fn pages_in(range: VirtAddrRange, align: PageSize) -> AxResult<DynPageIter<VirtAddr>> {
    DynPageIter::new(range.start, range.end, align as usize).ok_or(AxError::InvalidInput)
}

type PopulateCallback = Box<dyn FnOnce(&mut AddrSpace)>;

#[enum_dispatch]
pub trait BackendOps {
    /// Returns the page size of the backend.
    fn page_size(&self) -> PageSize;

    /// Map a memory region.
    fn map(&self, range: VirtAddrRange, flags: MappingFlags, pt: &mut PageTableCursor) -> AxResult;

    /// Unmap a memory region.
    fn unmap(&self, range: VirtAddrRange, pt: &mut PageTableCursor) -> AxResult;

    /// Called before a memory region is protected.
    fn on_protect(
        &self,
        _range: VirtAddrRange,
        _new_flags: MappingFlags,
        _pt: &mut PageTableCursor,
    ) -> AxResult {
        Ok(())
    }

    fn protect(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult {
        self.on_protect(range, flags, pt)?;
        Ok(pt.protect_region(range.start, range.size(), flags)?)
    }

    /// Populate a memory region and return how many pages now satisfy
    /// `access_flags`.
    ///
    /// If another thread has already mapped the page with sufficient permissions,
    /// treat it as populated.
    fn populate(
        &self,
        _range: VirtAddrRange,
        _flags: MappingFlags,
        _access_flags: MappingFlags,
        _pt: &mut PageTableCursor,
    ) -> AxResult<(usize, Option<PopulateCallback>)> {
        Ok((0, None))
    }

    /// Duplicates this mapping for use in a different page table.
    ///
    /// This differs from `clone`, which is designed for splitting a mapping
    /// within the same table.
    ///
    /// [`BackendOps::map`] will be latter called to the returned backend.
    fn clone_map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        old_pt: &mut PageTableCursor,
        new_pt: &mut PageTableCursor,
        new_aspace: &Arc<Mutex<AddrSpace>>,
    ) -> AxResult<Backend>;
}

/// A unified enum type for different memory mapping backends.
#[derive(Clone)]
#[enum_dispatch(BackendOps)]
pub enum Backend {
    Linear(linear::LinearBackend),
    Cow(cow::CowBackend),
    Shared(shared::SharedBackend),
    File(file::FileBackend),
}

impl MappingBackend for Backend {
    type Addr = VirtAddr;
    type Flags = MappingFlags;
    type PageTable = PageTable;

    fn map(&self, start: VirtAddr, size: usize, flags: MappingFlags, pt: &mut PageTable) -> bool {
        let range = VirtAddrRange::from_start_size(start, size);
        if let Err(err) = BackendOps::map(self, range, flags, &mut pt.cursor()) {
            warn!("Failed to map area: {:?}", err);
            false
        } else {
            true
        }
    }

    fn unmap(&self, start: VirtAddr, size: usize, pt: &mut PageTable) -> bool {
        let range = VirtAddrRange::from_start_size(start, size);
        if let Err(err) = BackendOps::unmap(self, range, &mut pt.cursor()) {
            warn!("Failed to unmap area: {:?}", err);
            false
        } else {
            true
        }
    }

    fn protect(
        &self,
        start: Self::Addr,
        size: usize,
        new_flags: Self::Flags,
        pt: &mut Self::PageTable,
    ) -> bool {
        let range = VirtAddrRange::from_start_size(start, size);
        let mut cursor = pt.cursor();
        if let Err(err) = BackendOps::protect(self, range, new_flags, &mut cursor) {
            warn!("Failed to protect area: {:?}", err);
            return false;
        }
        true
    }
}
