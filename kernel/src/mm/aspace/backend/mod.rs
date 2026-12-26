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

pub(in crate::mm::aspace) mod cow;
pub(super) use self::cow::init_frame_counters;
mod file;
mod linear;
mod shared;

pub(crate) use self::cow::{
    ELF_WS_RO_CAP, ELF_WS_RW_CAP, ElfEntryPage, ElfPages, ElfWsPage,
    SharedElfWorkingSet, install_elf_ro_page, install_elf_ro_ws, install_elf_rw_page,
    shared_ro_file_pages,
};
pub use self::shared::SharedPages;
use super::AddrSpace;

fn divide_page(size: usize, page_size: PageSize) -> usize {
    assert!(page_size.is_aligned(size), "unaligned");
    size >> (page_size as usize).trailing_zeros()
}

#[cfg(target_pointer_width = "64")]
use axhal::paging::{zero_page_4k, zero_page_prefix};

#[cfg(target_pointer_width = "32")]
unsafe fn zero_page_prefix(ptr: *mut u8, len: usize) {
    unsafe { core::ptr::write_bytes(ptr, 0, len) };
}

#[cfg(target_pointer_width = "32")]
unsafe fn zero_page_4k(ptr: *mut u8) {
    unsafe { core::ptr::write_bytes(ptr, 0, PAGE_SIZE_4K) };
}

// The bitmap allocator permits returning each constituent frame independently.
#[cfg(target_arch = "loongarch64")]
#[derive(Default)]
struct FrameRun {
    next_va: usize,
    next_pa: usize,
    left: usize,
    clean: bool,
}

#[cfg(target_arch = "loongarch64")]
fn alloc_frame_block() -> Option<PhysAddr> {
    let base = global_allocator().alloc_splittable_pages(4, UsageKind::VirtMem)?;
    Some(virt_to_phys(VirtAddr::from(base)))
}

#[cfg(target_arch = "loongarch64")]
impl FrameRun {
    fn take(&mut self, va: VirtAddr, available: usize) -> Option<(PhysAddr, bool)> {
        if self.left != 0 && self.next_va != va.as_usize() { *self = Self::default(); }
        if self.left == 0 {
            if available < 4 || va.as_usize() % (4 * PAGE_SIZE_4K) != 0 {
                return None;
            }
            // Prefer an already-zeroed 16 KiB aligned group from cache.zero
            // before hitting the bitmap allocator and zeroing on demand.
            let mut block = [0usize; 4];
            if global_allocator().take_clean_anon(&mut block, true) == 4 {
                self.next_pa = virt_to_phys(VirtAddr::from(block[0])).as_usize();
                self.next_va = va.as_usize();
                self.left = 4;
                self.clean = true;
            } else {
                // A larger allocation still consists of independently owned
                // base pages. Fragmentation falls back to a single TLB group.
                let mut pages = 1 << available.min(32).ilog2();
                self.next_pa = loop {
                    if pages == 4 { break alloc_frame_block()?.as_usize(); }
                    if let Some(addr) = global_allocator().alloc_splittable_pages(pages, UsageKind::VirtMem) {
                        break virt_to_phys(VirtAddr::from(addr)).as_usize();
                    }
                    pages /= 2;
                };
                self.next_va = va.as_usize();
                self.left = pages;
                self.clean = false;
            }
        }
        let frame = PhysAddr::from(self.next_pa);
        self.left -= 1;
        self.next_pa += PAGE_SIZE_4K;
        self.next_va += PAGE_SIZE_4K;
        Some((frame, self.clean))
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
        for off in (0..page_size).step_by(PAGE_SIZE_4K) {
            unsafe { zero_page_4k((vaddr + off).as_mut_ptr()) };
        }
    }
    let paddr = virt_to_phys(vaddr);

    Ok(paddr)
}

impl AddrSpace {
    /// Retain one more reference only for byte-identical content.
    ///
    /// # Safety
    /// The caller must retain an immutable pin to an initialized page
    /// at the supplied physical address for the whole call.
    #[cfg(all(feature = "dbo", any(target_arch = "riscv64", target_arch = "loongarch64")))]
    pub(crate) unsafe fn reuse_snapshot(pa:usize,data:&[u8])->Option<usize>{
        if data.len()!=PAGE_SIZE_4K {return None;}
        let frame=PhysAddr::from(pa);
        // SAFETY: the caller holds an immutable snapshot for this comparison.
        let old=unsafe { core::slice::from_raw_parts(phys_to_virt(frame).as_ptr(),PAGE_SIZE_4K) };
        if old!=data {return None;}
        cow::share_frame(frame).ok()?;
        Some(pa)
    }

    /// Allocate one owned COW frame independent of the file's cache.
    #[cfg(all(feature = "dbo", any(target_arch = "riscv64", target_arch = "loongarch64")))]
    pub(crate) fn snapshot_page(data:&[u8])->Option<PhysAddr>{
        if data.len()!=PAGE_SIZE_4K {return None;}
        let frame=alloc_frame(false,PageSize::Size4K).ok()?;
        // SAFETY: the allocation is fresh, exclusive and exactly one page.
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(),phys_to_virt(frame).as_mut_ptr(),PAGE_SIZE_4K) };
        Some(frame)
    }

    /// Collapse complete, private anonymous destination pages to one
    /// immutable value. Each installed PTE holds a separate COW reference.
    /// The common RX remap primitive flushes translations before returning
    /// retired frames and invalidates intersecting scan proofs.
    #[cfg(all(feature = "dbo", any(target_arch = "riscv64", target_arch = "loongarch64")))]
    pub(crate) fn fill_private_pages(&mut self, addr: usize, count: usize, byte: u8) -> usize {
        let va = VirtAddr::from(addr);
        if !axtask::SINGLE_CPU || addr & (PAGE_SIZE_4K - 1) != 0 || !(8..=128).contains(&count) {
            return 0;
        }
        let Some(a) = self.find_area(va) else { return 0 };
        if !matches!(a.backend(), Backend::Cow(c) if c.is_anonymous() && c.page_size() == PageSize::Size4K)
            || !a.flags().contains(MappingFlags::USER | MappingFlags::READ | MappingFlags::WRITE)
            || a.flags().intersects(MappingFlags::EXECUTE | MappingFlags::DEVICE | MappingFlags::UNCACHED)
            || (a.end()-va) / PAGE_SIZE_4K < count
        { return 0; }
        // A repeated overwrite need not replace any mappings when ALL
        // owners of this frame are precisely the PTEs being overwritten.
        // A fork, scan proof, socket pin or shared zero page adds an owner.
        if self.fill_window == Some((addr,addr + count*PAGE_SIZE_4K))
            && let Ok((pa,_,PageSize::Size4K)) = self.pt.query(va)
            && cow::owns_exactly(pa,count)
        {
            let expected = [pa.as_usize();32];
            if (0..count).step_by(32).all(|i| {
                self.pt.matches_readonly_4k(va + i*PAGE_SIZE_4K,&expected[..32.min(count-i)])
            }) {
                // SAFETY: on UP under the address-space lock and IRQ guard.
                // Each writable VMA page aliases this frame and all owners
                // are covered. There is no outstanding external reader.
                unsafe { core::ptr::write_bytes(phys_to_virt(pa).as_mut_ptr(),byte,PAGE_SIZE_4K) };
                return count;
            }
        }
        let Ok(frame) = alloc_frame(false, PageSize::Size4K) else { return 0 };
        let mut installed = 0;
        {
            let ptr = axhal::mem::phys_to_virt(frame).as_mut_ptr();
            // SAFETY: fresh, exclusively owned page. Initialize it in full
            // before publishing a read-only alias. No reference escapes.
            unsafe { core::ptr::write_bytes(ptr, byte, PAGE_SIZE_4K) };
            let page = unsafe { core::slice::from_raw_parts(ptr, PAGE_SIZE_4K) };
            let repeat = [page; 32];
            while installed < count {
                let n = (count-installed).min(repeat.len());
                // SAFETY: the initial allocation remains pinned until the
                // cursor is flushed and all PTE references have been taken.
                let done = unsafe { self.map_staged_rx(va + installed * PAGE_SIZE_4K, &repeat[..n]) };
                installed += done;
                if done != n { break; }
            }
        }
        Self::release_tx_frame(frame);
        installed
    }

    /// Initialize each new stack frame before publishing its PTE. The data
    /// ends exactly at top, so only the unused prefix needs to be zeroed.
    pub(crate) fn map_initial_stack(
        &mut self,
        top: VirtAddr,
        size: usize,
        data: &[u8],
    ) -> AxResult<VirtAddr> {
        if data.len() > size {
            return Err(AxError::ArgumentListTooLong);
        }
        let start = top - size;
        let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
        self.map(start, size, flags, false, Backend::new_alloc(start, PageSize::Size4K))?;
        let sp = top - data.len();
        let pages = data.len().div_ceil(PAGE_SIZE_4K);
        #[cfg(target_arch = "loongarch64")]
        let mut run = FrameRun::default();
        #[cfg(target_arch = "loongarch64")]
        let pages = if pages < 4 && size >= 16384 && top.as_usize() % 16384 == 0
            && let Some(pa) = alloc_frame_block()
        {
            // A full translation is optional. Fall back to the actual stack
            // footprint when the allocator cannot supply an aligned block.
            run = FrameRun {
                next_va: top.as_usize() - 16384,
                next_pa: pa.as_usize(),
                left: 4,
                clean: false,
            };
            4
        } else {
            pages
        };
        let mut addr = top - pages * PAGE_SIZE_4K;
        let mut pt = self.pt.cursor();
        while addr < top {
            let remaining = (top - addr) / PAGE_SIZE_4K;
            let first = addr;
            pt.map_4k_run(first, remaining, flags, || {
                #[cfg(target_arch = "loongarch64")]
                let frame = run.take(addr, (top - addr) / PAGE_SIZE_4K).map(|(pa, _)| pa);
                #[cfg(not(target_arch = "loongarch64"))]
                let frame: Option<PhysAddr> = None;
                let frame = frame.or_else(|| alloc_frame(false, PageSize::Size4K).ok())?;
                let dst = phys_to_virt(frame).as_mut_ptr();
                let pad = sp.as_usize().saturating_sub(addr.as_usize()).min(PAGE_SIZE_4K);
                // SAFETY: this unpublished frame is exclusively owned. A page
                // either lies wholly below sp or ends within [sp, top].
                unsafe {
                    zero_page_prefix(dst, pad);
                    if pad < PAGE_SIZE_4K {
                        let offset = addr + pad - sp;
                        let src = &data[offset..offset + (PAGE_SIZE_4K - pad)];
                        core::ptr::copy_nonoverlapping(src.as_ptr(), dst.add(pad), src.len());
                    }
                }
                addr += PAGE_SIZE_4K;
                crate::profile::inc_pf_anon();
                Some(frame)
            })?;
        }
        Ok(sp)
    }
}

fn dealloc_frame(frame: PhysAddr, align: PageSize) {
    let vaddr = phys_to_virt(frame);
    let page_size: usize = align.into();
    let num_pages = page_size / PAGE_SIZE_4K;
    global_allocator().dealloc_pages(vaddr.as_usize(), num_pages, UsageKind::VirtMem);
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
        let result = match self {
            Backend::Cow(cow) => cow.discard(range, &mut pt.cursor()),
            _ => BackendOps::unmap(self, range, &mut pt.cursor()),
        };
        if let Err(err) = result {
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
