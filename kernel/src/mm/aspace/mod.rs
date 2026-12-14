use alloc::sync::Arc;
use core::{fmt, ops::DerefMut};

use axerrno::{AxError, AxResult, ax_bail};
use axhal::{
    mem::phys_to_virt,
    paging::{MappingFlags, PageSize, PageTable},
    trap::PageFaultFlags,
};
use axsync::Mutex;
use memory_addr::{
    MemoryAddr, PAGE_SIZE_4K, PageIter4K, PhysAddr, VirtAddr, VirtAddrRange, is_aligned_4k,
};
use memory_set::{MemoryArea, MemorySet};

mod backend;

pub use self::backend::*;

/// The virtual memory address space.
pub struct AddrSpace {
    va_range: VirtAddrRange,
    areas: MemorySet<Backend>,
    mmap_hint: VirtAddr,
    pt: PageTable,
    last_anon_fault: VirtAddr,
    anon_fault_streak: u8,
    #[cfg(target_arch = "loongarch64")]
    scattered_writes: u8,
    #[cfg(target_arch = "loongarch64")]
    last_group_fault: VirtAddr,
    next_file_fault: Option<VirtAddr>,
    file_window: usize,
}

impl AddrSpace {
    /// Returns the address space base.
    pub const fn base(&self) -> VirtAddr {
        self.va_range.start
    }

    /// Returns the address space end.
    pub const fn end(&self) -> VirtAddr {
        self.va_range.end
    }

    /// Returns the address space size.
    pub fn size(&self) -> usize {
        self.va_range.size()
    }

    /// Returns the reference to the inner page table.
    pub const fn page_table(&self) -> &PageTable {
        &self.pt
    }

    /// Returns a mutable reference to the inner page table.
    pub const fn page_table_mut(&mut self) -> &mut PageTable {
        &mut self.pt
    }

    /// Returns the root physical address of the inner page table.
    pub const fn page_table_root(&self) -> PhysAddr {
        self.pt.root_paddr()
    }

    /// Checks if the address space contains the given address range.
    pub fn contains_range(&self, start: VirtAddr, size: usize) -> bool {
        self.va_range.contains(start) && (self.va_range.end - start) >= size
    }

    /// Creates a new empty address space.
    pub fn new_empty(base: VirtAddr, size: usize) -> AxResult<Self> {
        backend::init_frame_counters()?;
        Ok(Self {
            va_range: VirtAddrRange::from_start_size(base, size),
            areas: MemorySet::new(),
            mmap_hint: base,
            pt: PageTable::try_new().map_err(|_| AxError::NoMemory)?,
            last_anon_fault: VirtAddr::from(0),
            anon_fault_streak: 0,
            #[cfg(target_arch = "loongarch64")]
            scattered_writes: 0,
            #[cfg(target_arch = "loongarch64")]
            last_group_fault: VirtAddr::from(0),
            next_file_fault: None,
            file_window: 4,
        })
    }

    fn validate_region(&self, start: VirtAddr, size: usize) -> AxResult {
        if !self.contains_range(start, size) {
            ax_bail!(NoMemory, "address out of range");
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            ax_bail!(InvalidInput, "address is not aligned");
        }
        Ok(())
    }

    /// Finds a free area that can accommodate the given size.
    ///
    /// The search starts from the given hint address, and the area should be
    /// within the given limit range.
    ///
    /// Returns the start address of the free area. Returns None if no such area
    /// is found.
    pub fn find_free_area(
        &self,
        hint: VirtAddr,
        size: usize,
        limit: VirtAddrRange,
        align: usize,
    ) -> Option<VirtAddr> {
        self.areas.find_free_area(hint, size, limit, align)
    }

    /// Continue unhinted mmap searches near the last usable gap. Fall back
    /// to the full range if the tail cannot accommodate the request.
    pub fn find_mmap_area(
        &mut self,
        hint: VirtAddr,
        size: usize,
        align: usize,
    ) -> Option<VirtAddr> {
        let unhinted = hint.as_usize() == 0;
        let start = if unhinted { self.mmap_hint } else { hint };
        let address = self
            .find_free_area(start, size, self.va_range, align)
            .or_else(|| self.find_free_area(self.base(), size, self.va_range, align))?;
        if unhinted {
            // Start at the same address if the caller subsequently fails to map it.
            self.mmap_hint = address;
        }
        Some(address)
    }

    pub fn find_area(&self, vaddr: VirtAddr) -> Option<&MemoryArea<Backend>> {
        self.areas.find(vaddr)
    }

    /// Add a new linear mapping.
    ///
    /// See [`Backend`] for more details about the mapping backends.
    ///
    /// The `flags` parameter indicates the mapping permissions and attributes.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn map_linear(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
    ) -> AxResult {
        self.validate_region(start_vaddr, size)?;

        if !start_paddr.is_aligned_4k() {
            ax_bail!(InvalidInput, "address is not aligned");
        }

        let offset = start_vaddr.as_usize() as isize - start_paddr.as_usize() as isize;
        let area = MemoryArea::new(start_vaddr, size, flags, Backend::new_linear(offset));
        self.areas.map(area, &mut self.pt, false)?;
        Ok(())
    }

    pub fn map(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        populate: bool,
        backend: Backend,
    ) -> AxResult {
        self.validate_region(start, size)?;

        let area = MemoryArea::new(start, size, flags, backend);
        self.areas.map(area, &mut self.pt, false)?;
        if populate {
            self.populate_area(start, size, flags)?;
        }
        Ok(())
    }

    /// Expand an anonymous 4K heap mapping, extending the adjacent heap VMA
    /// in-place when flags match to avoid VMA fragmentation across `brk` calls.
    pub fn map_brk(&mut self, start: VirtAddr, size: usize, flags: MappingFlags) -> AxResult {
        self.validate_region(start, size)?;

        if self.areas.try_extend_prev(start, size, |prev| {
            prev.flags() == flags
                && matches!(
                    prev.backend(),
                    Backend::Cow(cow) if cow.is_anonymous() && cow.page_size() == PageSize::Size4K
                )
        })? {
            return Ok(());
        }

        let area = MemoryArea::new(start, size, flags, Backend::new_alloc(start, PageSize::Size4K));
        self.areas.map(area, &mut self.pt, false)?;
        Ok(())
    }

    /// Populates the area with physical frames, returning false if the area
    /// contains unmapped area.
    pub fn populate_area(
        &mut self,
        mut start: VirtAddr,
        size: usize,
        access_flags: MappingFlags,
    ) -> AxResult {
        self.validate_region(start, size)?;
        let end = start + size;

        let mut modify = self.pt.cursor();
        while let Some(area) = self.areas.find(start) {
            let range = VirtAddrRange::new(start, area.end().min(end));
            area.backend()
                .populate(range, area.flags(), access_flags, &mut modify)?;
            start = area.end();
            assert!(start.is_aligned_4k());
            if start >= end {
                break;
            }
        }

        if start < end {
            // If the area is not fully mapped, we return ENOMEM.
            ax_bail!(NoMemory);
        }

        Ok(())
    }

    // Prepare both boundaries before MemorySet edits any VMA. If allocating
    // a leaf table fails, all original mappings and permissions remain valid.
    fn prepare_edges(&mut self, start: VirtAddr, size: usize, new: Option<MappingFlags>) -> AxResult {
        if size == 0 {
            return Ok(());
        }
        for edge in [start, start + size] {
            let Some(area) = self.areas.find(edge) else { continue };
            if area.start() == edge || new == Some(area.flags()) {
                continue;
            }
            if !edge.is_aligned(area.backend().page_size()) {
                return Err(AxError::InvalidInput);
            }
            if !edge.is_aligned(PageSize::Size2M) && area.size() >= PageSize::Size2M as usize
                && matches!(area.backend(), Backend::Cow(cow) if cow.is_anonymous())
                && matches!(self.pt.query(edge), Ok((_, _, PageSize::Size2M)))
            {
                self.pt.cursor().split_2m(edge)?;
                crate::profile::inc_thp_split();
            }
        }
        Ok(())
    }

    /// MADV_DONTNEED drops private contents but leaves the VMA in place.
    /// Shared file mappings refault from their cache. Shared anonymous frames
    /// are pinned by SharedPages, so the hint cannot reclaim those frames.
    pub fn discard_pages(&mut self, start: VirtAddr, size: usize) -> AxResult {
        self.validate_region(start, size)?;
        self.prepare_edges(start, size, None)?;
        let end = start + size;
        let mut pos = start;
        let mut gap = false;
        while pos < end {
            let Some(area) = self.areas.find(pos).or_else(|| self.areas.iter_from(pos).next()) else {
                return Err(AxError::NoMemory);
            };
            if area.start() >= end { return Err(AxError::NoMemory); }
            gap |= area.start() > pos;
            let part = VirtAddrRange::new(pos.max(area.start()), end.min(area.end()));
            match area.backend() {
                Backend::Cow(cow) => cow.discard(part, &mut self.pt.cursor())?,
                Backend::File(file) => BackendOps::unmap(file, part, &mut self.pt.cursor())?,
                Backend::Shared(_) => (),
                Backend::Linear(_) => return Err(AxError::InvalidInput),
            }
            pos = part.end;
        }
        if gap { Err(AxError::NoMemory) } else { Ok(()) }
    }

    /// Removes mappings within the specified virtual address range.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn unmap(&mut self, start: VirtAddr, size: usize) -> AxResult {
        self.validate_region(start, size)?;

        self.prepare_edges(start, size, None)?;
        self.areas.unmap(start, size, &mut self.pt)?;
        self.mmap_hint = self.mmap_hint.min(start);
        if self.last_anon_fault >= start && self.last_anon_fault < start + size {
            self.last_anon_fault = VirtAddr::from(0);
            self.anon_fault_streak = 0;
        }
        #[cfg(target_arch = "loongarch64")]
        if self.last_group_fault >= start && self.last_group_fault < start + size {
            self.last_group_fault = VirtAddr::from(0);
            self.scattered_writes = 0;
        }
        Ok(())
    }

    /// To process data in this area with the given function.
    ///
    /// Now it supports reading and writing data in the given interval.
    fn process_area_data<F>(&self, start: VirtAddr, size: usize, access: MappingFlags, mut f: F) -> AxResult
    where
        F: FnMut(VirtAddr, usize, usize),
    {
        if !self.contains_range(start, size) {
            ax_bail!(InvalidInput, "address out of range");
        }
        let mut cnt = 0;
        // If start is aligned to 4K, start_align_down will be equal to start_align_up.
        let end_align_up = (start + size).align_up_4k();
        for vaddr in PageIter4K::new(start.align_down_4k(), end_align_up)
            .expect("Failed to create page iterator")
        {
            let (mut paddr, flags, _) = self.pt.query(vaddr).map_err(|_| AxError::BadAddress)?;
            if !flags.contains(access) {
                return Err(AxError::BadAddress);
            }

            let mut copy_size = (size - cnt).min(PAGE_SIZE_4K);

            if copy_size == 0 {
                break;
            }
            if vaddr == start.align_down_4k() && start.align_offset_4k() != 0 {
                let align_offset = start.align_offset_4k();
                copy_size = copy_size.min(PAGE_SIZE_4K - align_offset);
                paddr += align_offset;
            }
            f(phys_to_virt(paddr), cnt, copy_size);
            cnt += copy_size;
        }
        Ok(())
    }

    /// To read data from the address space.
    ///
    /// # Arguments
    ///
    /// * `start` - The start virtual address to read.
    /// * `buf` - The buffer to store the data.
    pub fn read(&self, start: VirtAddr, buf: &mut [u8]) -> AxResult {
        self.process_area_data(start, buf.len(), MappingFlags::READ, |src, offset, read_size| unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), buf.as_mut_ptr().add(offset), read_size);
        })
    }

    /// To write data to the address space.
    ///
    /// # Arguments
    ///
    /// * `start_vaddr` - The start virtual address to write.
    /// * `buf` - The buffer to write to the address space.
    pub fn write(&self, start: VirtAddr, buf: &[u8]) -> AxResult {
        self.process_area_data(start, buf.len(), MappingFlags::WRITE, |dst, offset, write_size| unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr().add(offset), dst.as_mut_ptr(), write_size);
        })
    }

    /// Updates mapping within the specified virtual address range.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn protect(&mut self, start: VirtAddr, size: usize, flags: MappingFlags) -> AxResult {
        self.validate_region(start, size)?;

        self.prepare_edges(start, size, Some(flags))?;
        self.areas
            .protect(start, size, |old| (old != flags).then_some(flags), &mut self.pt)?;

        Ok(())
    }

    /// Removes all mappings in the address space.
    pub fn clear(&mut self) {
        if !self.areas.is_empty() && axhal::cpu_num() == 1 {
            // COW unmap releases frames as it walks. Exclude user execution
            // on this CPU until the stale translations have been invalidated.
            let areas = core::mem::take(&mut self.areas);
            {
                let _guard = kernel_guard::NoPreempt::new();
                let mut cursor = self.pt.cursor();
                cursor.request_root_flush();
                for area in areas.iter() {
                    BackendOps::unmap(area.backend(), area.va_range(), &mut cursor).unwrap();
                }
            }
            // File and shared backends can run destructors. Drop them only
            // after the fence and with normal scheduling restored.
            drop(areas);
        } else {
            self.areas.clear(&mut self.pt).unwrap();
        }
        self.next_file_fault = None;
        self.file_window = 4;
        self.mmap_hint = self.base();
        self.last_anon_fault = VirtAddr::from(0);
        self.anon_fault_streak = 0;
        #[cfg(target_arch = "loongarch64")]
        {
            self.last_group_fault = VirtAddr::from(0);
            self.scattered_writes = 0;
        }
    }

    /// Checks whether an access to the specified memory region is valid.
    ///
    /// Returns `true` if the memory region given by `range` is all mapped and
    /// has proper permission flags (i.e. containing `access_flags`).
    pub fn can_access_range(
        &self,
        start: VirtAddr,
        size: usize,
        access_flags: MappingFlags,
    ) -> bool {
        let Some(mut range) = VirtAddrRange::try_from_start_size(start, size) else {
            return false;
        };
        let Some(first) = self.areas.find(range.start) else {
            return false;
        };
        for area in self.areas.iter_from(first.start()) {
            if area.start() > range.start {
                return false;
            }

            // This area overlaps with the memory region
            if !area.flags().contains(access_flags) {
                return false;
            }

            range.start = area.end();
            if range.is_empty() {
                return true;
            }
        }

        false
    }

    /// Handles a page fault at the given address.
    ///
    /// `access_flags` indicates the access type that caused the page fault.
    ///
    /// Returns `true` if the page fault is handled successfully (not a real
    /// fault).
    pub fn handle_page_fault(&mut self, vaddr: VirtAddr, access_flags: PageFaultFlags) -> bool {
        if !self.va_range.contains(vaddr) {
            return false;
        }
        if let Some(area) = self.areas.find(vaddr) {
            let flags = area.flags();
            if flags.contains(access_flags) {
                if let Backend::Cow(cow) = area.backend()
                    && cow.is_anonymous()
                    && cow.page_size() == PageSize::Size4K
                {
                    let fault_page = vaddr.align_down_4k();
                    #[cfg(feature = "profile")]
                    if access_flags.contains(MappingFlags::WRITE)
                        && area.end().as_usize() != crate::config::USER_STACK_TOP
                    {
                        crate::profile::anon_write_fault(area.size());
                    }
                    // Adjacent but distinct reservations do not establish a stream.
                    let sequential = self.last_anon_fault >= area.start()
                        && self.last_anon_fault.as_usize() != 0
                        && fault_page == self.last_anon_fault + PAGE_SIZE_4K;
                    // Keep isolated writes in sparse reservations lazy. Besides
                    // compact VMAs, accept a naturally aligned first write or
                    // a short stride crossing a leaf boundary in either direction.
                    const THP: usize = PageSize::Size2M as usize;
                    if area.size() >= THP && access_flags.contains(MappingFlags::WRITE)
                        && area.end().as_usize() != crate::config::USER_STACK_TOP
                    {
                        let base = fault_page.align_down(THP);
                        let last = self.last_anon_fault;
                        let crossing = last >= area.start() && last < area.end()
                            && last.align_down(THP) != base
                            && last.as_usize().abs_diff(fault_page.as_usize()) <= 16 * PAGE_SIZE_4K;
                        let aligned_start = fault_page == area.start() && area.size().is_multiple_of(THP);
                        if base >= area.start() && base + THP <= area.end()
                            && (area.size() <= 2 * THP || aligned_start || crossing)
                            && cow.try_thp(base, flags, &mut self.pt.cursor())
                        {
                            self.last_anon_fault = if crossing && last > fault_page {
                                base
                            } else {
                                base + THP - PAGE_SIZE_4K
                            };
                            self.anon_fault_streak = 2;
                            return true;
                        }
                    }
                    let max_pages = if sequential {
                        let avail_pages = (area.end() - fault_page) / PAGE_SIZE_4K;
                        let target = match self.anon_fault_streak {
                            0 => 4,
                            1 => 8,
                            _ => 16,
                        };
                        avail_pages.clamp(1, target)
                    } else {
                        1
                    };
                    #[cfg(target_arch = "loongarch64")]
                    let max_pages = if access_flags.contains(MappingFlags::WRITE) {
                        const BLOCK: usize = 4 * PAGE_SIZE_4K;
                        let base = fault_page.align_down(BLOCK);
                        let full = base >= area.start() && base + BLOCK <= area.end();
                        let stack_top = area.end().as_usize() == crate::config::USER_STACK_TOP
                            && fault_page + PAGE_SIZE_4K == area.end();

                        // A ragged edge cannot form a large translation. Never
                        // allocate a whole physical block to fill just its tail.
                        let mapped = full && self.pt.query(fault_page).is_ok();
                        let initial_heap = area.start().as_usize() == crate::config::USER_HEAP_BASE;
                        // A brk extension can enlarge the initial VMA before its first
                        // write. Keep the initial heap's grouping policy in that prefix.
                        let heap_prefix = initial_heap
                            && base < area.start() + crate::config::USER_HEAP_SIZE;
                        // A compact reservation has a bounded first-touch cost. Stop
                        // speculating after repeated disconnected writes, including in
                        // grown heaps outside the prefix. Large sparse VMAs stay lazy.
                        let compact = area.size() <= 16 * BLOCK;
                        // Only full blocks can contribute to a large translation.
                        // Keep their history across ragged edges and VMA switches.
                        let previous = self.last_group_fault;
                        let recent = previous.align_down(BLOCK)
                            == self.last_anon_fault.align_down(BLOCK);
                        // A sparse first half cannot be paired with a full block.
                        // Check its admission history before counting this write.
                        let same_pair = previous.as_usize() != 0
                            && self.scattered_writes < 2
                            && (compact || recent)
                            && previous >= area.start()
                            && previous < area.end()
                            && previous.align_down(2 * BLOCK) == base.align_down(2 * BLOCK)
                            && previous.align_down(BLOCK) != base;
                        if full {
                            if (sequential && recent) || mapped || stack_top || heap_prefix || !compact
                                || previous.as_usize() == 0
                            {
                                self.scattered_writes = 0;
                            } else if previous.align_down(BLOCK) != base {
                                self.scattered_writes = self.scattered_writes.saturating_add(1);
                            }
                            self.last_group_fault = fault_page;
                        }
                        // A second half touched out of order can still complete the
                        // 32 KiB TLB pair. Never map the other half speculatively.
                        let grouped = full
                            && (mapped || stack_top || heap_prefix || same_pair
                                || (compact && self.scattered_writes < 2));
                        if grouped && (mapped || fault_page != base)
                            && cow.populate_private_block(base, flags, &mut self.pt.cursor())
                        {
                            self.last_anon_fault = base + BLOCK - PAGE_SIZE_4K;
                            self.anon_fault_streak = 0;
                            return true;
                        }
                        if grouped && !mapped && fault_page == base {
                            // Fresh aligned first write: map a run in one leaf
                            // walk, stopping at any existing PTE in the block.
                            max_pages.max(4)
                        } else if sequential && fault_page != base {
                            max_pages.min((base + BLOCK - fault_page) / PAGE_SIZE_4K)
                        } else {
                            max_pages
                        }
                    } else {
                        max_pages
                    };
                    return match cow.populate_anon_batch(
                        fault_page,
                        max_pages,
                        flags,
                        access_flags,
                        &mut self.pt.cursor(),
                    ) {
                        Ok(0) => {
                            warn!("No pages populated for {vaddr:?} ({flags:?})");
                            false
                        }
                        Ok(n) => {
                            self.last_anon_fault = fault_page + (n - 1) * PAGE_SIZE_4K;
                            self.anon_fault_streak = if sequential && n > 1 {
                                self.anon_fault_streak.saturating_add(1)
                            } else {
                                0
                            };
                            true
                        }
                        Err(err) => {
                            warn!("Failed to populate pages for {vaddr:?} ({flags:?}): {err}");
                            false
                        }
                    };
                }
                let page_size = area.backend().page_size();
                #[cfg(target_arch = "loongarch64")]
                if let Backend::Cow(cow) = area.backend()
                    && !flags.contains(MappingFlags::WRITE) && page_size == PageSize::Size4K {
                    let base = VirtAddr::from(vaddr.as_usize() & !0x3fff);
                    if base >= area.start() && base + 16384 <= area.end()
                        && cow.prefault_elf_block(base, flags, &mut self.pt.cursor())
                    {
                        return true;
                    }
                }
                let populate_result = area.backend().populate(
                    VirtAddrRange::from_start_size(vaddr.align_down(page_size), page_size as _),
                    flags,
                    access_flags,
                    &mut self.pt.cursor(),
                );
                if !access_flags.contains(MappingFlags::WRITE)
                    && matches!(&populate_result, Ok((1, _)))
                {
                    let page = vaddr.align_down_4k();
                    let first = page + PAGE_SIZE_4K;
                    match area.backend() {
                        Backend::File(file) => {
                            let extra = if self.next_file_fault == Some(page) {
                                let count = ((area.end() - first) / PAGE_SIZE_4K)
                                    .min(self.file_window - 1);
                                let mapped = file.map_resident_followers(
                                    first,
                                    count,
                                    flags,
                                    &mut self.pt.cursor(),
                                );
                                self.file_window = if mapped == count {
                                    (self.file_window * 2).min(16)
                                } else {
                                    4
                                };
                                mapped
                            } else {
                                self.file_window = 4;
                                0
                            };
                            self.next_file_fault = Some(first + extra * PAGE_SIZE_4K);
                        }
                        Backend::Cow(cow) if !flags.contains(MappingFlags::WRITE) => {
                            let extra = if self.next_file_fault == Some(page) {
                                let count = ((area.end() - first) / PAGE_SIZE_4K)
                                    .min(self.file_window - 1);
                                let mapped = cow.map_ro_file_followers::<1>(
                                    first,
                                    count,
                                    flags,
                                    &mut self.pt.cursor(),
                                );
                                self.file_window = if mapped == count {
                                    (self.file_window * 2).min(16)
                                } else {
                                    4
                                };
                                mapped
                            } else {
                                self.file_window = 4;
                                0
                            };
                            self.next_file_fault = Some(first + extra * PAGE_SIZE_4K);
                        }
                        _ => {}
                    }
                }
                return match populate_result {
                    Ok((n, callback)) => {
                        if let Some(cb) = callback {
                            cb(self);
                        }
                        if n == 0 {
                            // LA can cache the invalid half of an adjacent TLB pair.
                            // A subsequent eager mapping (e.g. shared memory) needs
                            // no demand population. The invalid-entry trap already
                            // evicted the pair; retry only if the real PTE permits it.
                            #[cfg(target_arch = "loongarch64")]
                            if self.pt.query(vaddr).is_ok_and(|(_, perm, _)| perm.contains(access_flags)) {
                                return true;
                            }
                            warn!("No pages populated for {vaddr:?} ({flags:?})");
                            false
                        } else {
                            true
                        }
                    }
                    Err(err) => {
                        warn!("Failed to populate pages for {vaddr:?} ({flags:?}): {err}");
                        false
                    }
                };
            }
        }
        false
    }

    /// Attempts to clone the current address space into a new one.
    ///
    /// This method creates a new empty address space with the same base and
    /// size, then iterates over all memory areas in the original address
    /// space to copy or share their mappings into the new one.
    pub fn try_clone(&mut self) -> AxResult<Arc<Mutex<Self>>> {
        let new_aspace = Arc::new(Mutex::new(Self::new_empty(self.base(), self.size())?));
        let new_aspace_clone = new_aspace.clone();

        let mut guard = new_aspace.lock();

        let mut self_modify = self.pt.cursor();
        for area in self.areas.iter() {
            let new_backend = area.backend().clone_map(
                area.va_range(),
                area.flags(),
                &mut self_modify,
                &mut guard.pt.cursor(),
                &new_aspace_clone,
            )?;

            let new_area = MemoryArea::new(area.start(), area.size(), area.flags(), new_backend);
            let aspace = guard.deref_mut();
            if matches!(new_area.backend(), Backend::Cow(_)) {
                // clone_map installed exactly the parent's resident pages.
                // Replaying the file fault-around hook here could populate
                // cold pages that the parent never touched.
                aspace.areas.append_mapped(new_area)?;
            } else {
                aspace.areas.map(new_area, &mut aspace.pt, false)?;
            }
        }
        drop(guard);

        Ok(new_aspace)
    }

    /// Returns an iterator over the memory areas.
    ///
    /// This is required for `procfs` to generate `/proc/pid/maps`.
    /// Exposing internal state for system introspection is a standard practice.
    pub fn areas(&self) -> impl Iterator<Item = &MemoryArea<Backend>> {
        self.areas.iter()
    }
}

impl fmt::Debug for AddrSpace {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("AddrSpace")
            .field("va_range", &self.va_range)
            .field("page_table_root", &self.pt.root_paddr())
            .field("areas", &self.areas)
            .finish()
    }
}

impl Drop for AddrSpace {
    fn drop(&mut self) {
        self.clear();
    }
}
