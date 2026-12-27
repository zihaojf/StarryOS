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

#[repr(C)]
#[derive(Clone, Copy)]
struct AnonLeafSlot {
    vma_start: usize,
    vma_end: usize,
    region: usize,
    leaf_ptr: usize,
    dirty_ptr: usize,
    pte_flags: usize,
    alt_start: usize,
    alt_end: usize,
}

#[repr(C)]
struct AnonFaultFast {
    valid: usize,
    pt_root: usize,
    ring_ptr: usize,
    ring_len: usize,
    slots: [AnonLeafSlot; 8],
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(never)]
fn refill_anon_ring(ring: &mut [usize]) -> usize {
    // The pool returns direct-map addresses. Never expose a dirty page or
    // publish the length until every slot has been converted for the fault path.
    let (count, clean) = axalloc::global_allocator().try_take_cached_anon(ring, 32);
    for addr in &mut ring[clean..count] {
        // SAFETY: cache removal transfers exclusive ownership of the full page.
        unsafe { axhal::paging::zero_page_4k(*addr as *mut u8) };
    }
    for addr in &mut ring[..count] {
        *addr = axhal::mem::virt_to_phys(VirtAddr::from(*addr)).as_usize();
    }
    count
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
unsafe extern "C" {
    static mut AXCPU_ANON_FAULT_FAST: AnonFaultFast;
}

#[inline(always)]
fn anon_fault_disarm() {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    unsafe {
        let fast = &raw mut AXCPU_ANON_FAULT_FAST;
        core::ptr::write_volatile(&raw mut (*fast).valid, 0);
        core::ptr::write_volatile(&raw mut (*fast).pt_root, 0);
    }
}

/// Synchronize an already-armed anonymous leaf slot when `map_brk` extends
/// its adjacent writable anonymous 4K VMA in-place within the same 2 MiB region.
#[inline(always)]
fn extend_anon_fault_fast(start: VirtAddr, size: usize) {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    {
        if size == 0 {
            return;
        }
        let s = start.as_usize();
        let Some(end) = s.checked_add(size) else { return };
        let region_start = s >> 21;
        let region_end = (end - 1) >> 21;
        if region_start != region_end {
            return;
        }
        let pt_root: usize;
        #[cfg(target_arch = "riscv64")]
        unsafe {
            core::arch::asm!("csrr {}, satp", out(reg) pt_root, options(nomem, nostack));
        }
        #[cfg(target_arch = "loongarch64")]
        unsafe {
            core::arch::asm!("csrrd {}, 0x19", out(reg) pt_root, options(nomem, nostack));
        }
        // SAFETY: SINGLE_CPU with interrupts disabled (NOWAIT brk fast path).
        unsafe {
            let fast = &raw mut AXCPU_ANON_FAULT_FAST;
            if core::ptr::read_volatile(&raw const (*fast).valid) == 0
                || core::ptr::read_volatile(&raw const (*fast).pt_root) != pt_root
            {
                return;
            }
            let slot = &raw mut (*fast).slots[region_start & 7];
            if core::ptr::read_volatile(&raw const (*slot).region) == region_start
                && core::ptr::read_volatile(&raw const (*slot).vma_end) == s
            {
                core::ptr::write_volatile(&raw mut (*slot).vma_end, end);
            }
        }
    }
}

/// Install a pre-zeroed 4K anonymous writable page directly via the armed
/// RV64 leaf slot without walking the page table or locking the allocator.
#[cfg(target_arch = "riscv64")]
#[inline(always)]
fn try_install_from_fast_slot_rv(page: VirtAddr, probe_previous: bool) -> bool {
    if !axtask::SINGLE_CPU || axtask::future::has_realtime_timer() {
        return false;
    }
    let va = page.as_usize();
    let region = va >> 21;
    let idx = (va >> 12) & 511;
    let pt_root: usize;
    unsafe {
        core::arch::asm!("csrr {}, satp", out(reg) pt_root, options(nomem, nostack));
    }
    // SAFETY: SINGLE_CPU with interrupts disabled and address space locked.
    unsafe {
        let fast = &raw mut AXCPU_ANON_FAULT_FAST;
        if core::ptr::read_volatile(&raw const (*fast).valid) == 0
            || core::ptr::read_volatile(&raw const (*fast).pt_root) != pt_root
        {
            return false;
        }
        let len = core::ptr::read_volatile(&raw const (*fast).ring_len);
        if len == 0 {
            return false;
        }
        let slot = &raw const (*fast).slots[region & 7];
        if core::ptr::read_volatile(&raw const (*slot).region) != region
            || va < core::ptr::read_volatile(&raw const (*slot).vma_start)
            || va >= core::ptr::read_volatile(&raw const (*slot).vma_end)
        {
            return false;
        }
        let leaf = core::ptr::read_volatile(&raw const (*slot).leaf_ptr) as *mut usize;
        let pte_ptr = leaf.add(idx);
        if *pte_ptr != 0 {
            return false;
        }
        if probe_previous {
            // Sample only the preceding PTE in this same leaf. Sv39 V/R/W/U
            // excludes absent, shared-zero, COW and PROT_NONE mappings. A/D
            // are preset by new_page, so they cannot show actual access.
            const USER_RW: usize = 0b1_0111;
            if idx == 0 || core::ptr::read_volatile(pte_ptr.sub(1)) & USER_RW != USER_RW {
                return false;
            }
        }
        let ring = core::ptr::read_volatile(&raw const (*fast).ring_ptr) as *const usize;
        let new_len = len - 1;
        let pa = *ring.add(new_len);
        core::ptr::write_volatile(&raw mut (*fast).ring_len, new_len);
        let pte_flags = core::ptr::read_volatile(&raw const (*slot).pte_flags);
        *pte_ptr = ((pa >> 12) << 10) | pte_flags;
        let dirty = core::ptr::read_volatile(&raw const (*slot).dirty_ptr) as *mut u32;
        if !dirty.is_null() {
            *dirty |= 1u32 << (idx >> 4);
        }
        true
    }
}

// Avoid splitting 2 MiB leaves or iterating over an empty virtual reservation.
// With no RT deadline this retains the single sparse walk for the entire VMA.
#[inline]
fn edit_end(
    cursor: &mut axhal::paging::PageTableCursor,
    start: VirtAddr,
    end: VirtAddr,
) -> VirtAddr {
    const SLOTS: usize = 128;
    if end - start > SLOTS * PAGE_SIZE_4K && axtask::future::has_realtime_timer() {
        cursor.leaf_batch_end(start, end, SLOTS).unwrap_or(end)
    } else {
        end
    }
}

// Some allocators grow by equal-sized extents and only touch a
// handful of metadata pages in each. Learn offsets from real faults,
// never from speculative mappings. No physical addresses are retained.
#[derive(Default)]
struct HeapWrites {
    start: usize,
    len: usize,
    observed: u64,
    previous: u64,
    credit: u8,
    issued: bool,
}

impl HeapWrites {
    fn extend(&mut self, start: usize, len: usize) -> u64 {
        let contiguous = self.len == len && self.start + len == start;
        self.start = start;
        self.len = len;
        let seen = core::mem::take(&mut self.observed);
        if !contiguous {
            self.previous = 0;
            self.credit = 0;
        } else if !self.issued {
            // Prefer demand paging for dense growth or for tail writes,
            // which already have a dedicated single-page strategy.
            let n = seen.count_ones();
            self.credit = if seen == self.previous && (2..=4).contains(&n)
                && seen & (1 << (len / PAGE_SIZE_4K - 1)) == 0
            { 4 } else { 0 };
            self.previous = seen;
        } else if seen != 0 {
            self.credit = 0;
            self.previous = 0;
        }
        self.issued = self.credit != 0;
        if !self.issued { return 0; }
        self.credit -= 1;
        self.previous
    }
}

/// Authoritative compact descriptor for a small (up to 1 MiB) private anonymous
/// 4K mapping. Entries stored in `CompactAnonTable` do NOT exist in
/// `AddrSpace.areas`; they are materialized into `MemoryArea<Backend::Cow>`
/// only on complex operations (fork, partial edit, non-fast lookup).
#[derive(Clone, Copy)]
struct CompactAnon {
    start: usize,
    end: usize,
    /// `0` when no guard prefix is active; otherwise `start < guard_end < end`.
    guard_end: usize,
    flags: MappingFlags,
    /// True once at least one page in `[start, end)` may have a PTE installed.
    dirty: bool,
}

#[derive(Default)]
struct CompactAnonTable {
    entries: alloc::vec::Vec<CompactAnon>,
    gap_start: usize,
    gap_end: usize,
    last: usize,
}

impl CompactAnonTable {
    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline(always)]
    fn invalidate_gap(&mut self) {
        self.gap_start = 0;
        self.gap_end = 0;
    }

    #[inline(always)]
    fn gap_disjoint(&self, start: usize, end: usize) -> bool {
        // Heap growth is commonly below every anonymous reservation.
        // The compact table stays ordered and disjoint.
        if self.entries.is_empty() || end <= self.entries[0].start
            || start >= self.entries[self.entries.len() - 1].end
        {
            return true;
        }
        let idx = self.entries.partition_point(|e| e.end <= start);
        self.entries.get(idx).is_none_or(|e| e.start >= end)
    }

    #[inline(always)]
    fn find_idx(&self, addr: usize) -> Option<usize> {
        let len = self.entries.len();
        if len == 0 {
            return None;
        }
        let hint = self.last.min(len - 1);
        let e = unsafe { self.entries.get_unchecked(hint) };
        if addr >= e.start && addr < e.end {
            return Some(hint);
        }
        // Compact VMAs are sorted and disjoint. A fault in the regular
        // heap or stack often lies entirely outside their address span.
        if addr >= self.entries[len - 1].end || addr < self.entries[0].start {
            return None;
        }
        let idx = self.entries.partition_point(|x| x.end <= addr);
        let cand = self.entries.get(idx)?;
        (addr >= cand.start && addr < cand.end).then_some(idx)
    }
}

/// The virtual memory address space.
pub struct AddrSpace {
    va_range: VirtAddrRange,
    areas: MemorySet<Backend>,
    compact: CompactAnonTable,
    mmap_hint: VirtAddr,
    pt: PageTable,
    last_anon_fault: VirtAddr,
    anon_fault_streak: u8,
    heap_writes: HeapWrites,
    #[cfg(target_arch = "riscv64")]
    brk_probe: VirtAddr,
    #[cfg(target_arch = "riscv64")]
    brk_prefetch_left: u8,
    #[cfg(target_arch = "loongarch64")]
    scattered_writes: u8,
    #[cfg(target_arch = "loongarch64")]
    last_group_fault: VirtAddr,
    next_file_fault: Option<VirtAddr>,
    file_window: usize,
    fresh_anon: Option<VirtAddrRange>,
    /// Number of anonymous 4K VMAs with a folded PROT_NONE guard prefix.
    guard_vma_count: usize,
    /// Direct-mapped cache mapping immutable `CowFrames` batch IDs to validated
    /// runs within the current `pt.verified_epoch()`.
    staged_id_cache: [(usize, u64, usize, u64); 16],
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
    // Let callers initialize the empty inline page-table buffers directly
    // in their final storage instead of moving them through a Result.
    #[inline(always)]
    pub fn new_empty(base: VirtAddr, size: usize) -> AxResult<Self> {
        backend::init_frame_counters()?;
        Ok(Self {
            va_range: VirtAddrRange::from_start_size(base, size),
            areas: MemorySet::new(),
            compact: CompactAnonTable::default(),
            mmap_hint: base,
            pt: PageTable::try_new().map_err(|_| AxError::NoMemory)?,
            last_anon_fault: VirtAddr::from(0),
            anon_fault_streak: 0,
            heap_writes: HeapWrites::default(),
            #[cfg(target_arch = "riscv64")]
            brk_probe: VirtAddr::from(0),
            #[cfg(target_arch = "riscv64")]
            brk_prefetch_left: 0,
            #[cfg(target_arch = "loongarch64")]
            scattered_writes: 0,
            #[cfg(target_arch = "loongarch64")]
            last_group_fault: VirtAddr::from(0),
            next_file_fault: None,
            file_window: 4,
            fresh_anon: None,
            guard_vma_count: 0,
            staged_id_cache: [(0, 0, 0, 0); 16],
        })
    }

    /// Materialize folded guard prefixes in `[start, end)` into real PROT_NONE VMAs.
    #[inline(always)]
    fn materialize_guards_in_range(&mut self, start: VirtAddr, end: VirtAddr) -> AxResult {
        if self.guard_vma_count == 0 {
            return Ok(());
        }
        self.materialize_guards_slow(start, end)
    }

    #[inline(never)]
    fn materialize_guards_slow(&mut self, start: VirtAddr, end: VirtAddr) -> AxResult {
        let mut to_split: alloc::vec::Vec<(VirtAddr, VirtAddr)> = alloc::vec::Vec::new();
        if let Some(first) = self.areas.find(start)
            && first.start() < end
            && let Backend::Cow(cow) = first.backend()
        {
            let ge = cow.guard_end();
            if ge != 0 {
                to_split.push((first.start(), VirtAddr::from(ge)));
            }
        }
        for area in self.areas.iter_from(start) {
            if area.start() >= end {
                break;
            }
            if let Backend::Cow(cow) = area.backend() {
                let ge = cow.guard_end();
                if ge != 0 && to_split.last().is_none_or(|&(s, _)| s != area.start()) {
                    to_split.push((area.start(), VirtAddr::from(ge)));
                }
            }
        }
        for (vma_start, guard_end) in to_split {
            let guard_len = guard_end - vma_start;
            self.areas
                .protect_meta_only(vma_start, guard_len, |_| Some(MappingFlags::USER))?;
            if let Some(a) = self.areas.find(vma_start)
                && let Backend::Cow(cow) = a.backend()
            {
                cow.set_guard_end(0);
            }
            if let Some(a) = self.areas.find(guard_end)
                && let Backend::Cow(cow) = a.backend()
            {
                cow.set_guard_end(0);
            }
            self.guard_vma_count = self.guard_vma_count.saturating_sub(1);
        }
        Ok(())
    }

    #[inline(always)]
    fn invalidate_fresh(&mut self, start: VirtAddr, end: VirtAddr) {
        if let Some(fresh) = self.fresh_anon
            && start < fresh.end
            && end > fresh.start
        {
            self.fresh_anon = None;
        }
    }

    #[inline(always)]
    fn invalidate_fresh_addr(&mut self, vaddr: VirtAddr) {
        if let Some(fresh) = self.fresh_anon
            && fresh.contains(vaddr)
        {
            self.fresh_anon = None;
        }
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

    #[inline(always)]
    pub(crate) fn compact_flags(&self, vaddr: VirtAddr) -> Option<MappingFlags> {
        let idx = self.compact.find_idx(vaddr.as_usize())?;
        let e = &self.compact.entries[idx];
        Some(if vaddr.as_usize() < e.guard_end {
            MappingFlags::USER
        } else {
            e.flags
        })
    }

    #[inline(always)]
    fn materialize_compact_in_range(&mut self, start: VirtAddr, end: VirtAddr) -> AxResult {
        if self.compact.is_empty() {
            return Ok(());
        }
        self.materialize_compact_range_slow(start.as_usize(), end.as_usize())
    }

    #[inline(never)]
    fn materialize_compact_range_slow(&mut self, start: usize, end: usize) -> AxResult {
        let first = self.compact.entries.partition_point(|e| e.end <= start);
        let mut last = first;
        while last < self.compact.entries.len() && self.compact.entries[last].start < end {
            last += 1;
        }
        if first == last {
            return Ok(());
        }
        self.compact.invalidate_gap();
        self.compact.last = 0;
        // Only the area tree and page table are populated below. Keep the
        // compact table's drain in place, including its normal error cleanup.
        for e in self.compact.entries.drain(first..last) {
            let backend = Backend::new_alloc(VirtAddr::from(e.start), PageSize::Size4K);
            if e.guard_end != 0 {
                if let Backend::Cow(cow) = &backend {
                    cow.set_guard_end(e.guard_end);
                }
                self.guard_vma_count += 1;
            }
            let area = MemoryArea::new(
                VirtAddr::from(e.start),
                e.end - e.start,
                e.flags,
                backend,
            );
            self.areas.map(area, &mut self.pt, false)?;
        }
        Ok(())
    }

    pub(crate) fn materialize_compact_all(&mut self) -> AxResult {
        if self.compact.is_empty() {
            return Ok(());
        }
        self.materialize_compact_range_slow(0, usize::MAX)
    }

    /// Authoritative fast-path `mmap` for small (up to 1 MiB) unhinted private
    /// anonymous 4K mappings. Inserts directly into `self.compact` without
    /// creating a `CowBackend`, `MemoryArea`, or touching `self.areas`.
    #[inline]
    pub(crate) fn try_mmap_compact_anon(
        &mut self,
        size: usize,
        flags: MappingFlags,
    ) -> Option<AxResult<VirtAddr>> {
        if size == 0 || size > 256 * PAGE_SIZE_4K {
            return None;
        }
        let align = if cfg!(target_arch = "loongarch64") && size >= 16384 {
            32 * 1024
        } else {
            PAGE_SIZE_4K
        };
        let mut start = (self.compact.gap_start + (align - 1)) & !(align - 1);
        let mut end = start.checked_add(size)?;
        if self.compact.gap_start >= self.compact.gap_end || end > self.compact.gap_end {
            const CHUNK: usize = 16 * 1024 * 1024;
            let gap = self
                .areas
                .find_free_area(self.mmap_hint, CHUNK, self.va_range, 32 * 1024)
                .or_else(|| self.areas.find_free_area(self.base(), CHUNK, self.va_range, 32 * 1024))?;
            let g_start = gap.as_usize();
            let g_end = g_start.checked_add(CHUNK)?;
            if !self.compact.gap_disjoint(g_start, g_end) {
                return None;
            }
            self.compact.gap_start = g_start;
            self.compact.gap_end = g_end;
            start = g_start;
            end = start.checked_add(size)?;
        }
        self.compact.gap_start = end;
        self.mmap_hint = VirtAddr::from(end);
        let entry = CompactAnon {
            start,
            end,
            guard_end: 0,
            flags,
            dirty: false,
        };
        let idx = if self.compact.entries.last().is_none_or(|e| e.end <= start) {
            let i = self.compact.entries.len();
            self.compact.entries.push(entry);
            i
        } else {
            let i = self.compact.entries.partition_point(|e| e.start < start);
            self.compact.entries.insert(i, entry);
            i
        };
        self.compact.last = idx;
        Some(Ok(VirtAddr::from(start)))
    }

    /// Authoritative in-place `mprotect` for a `CompactAnon` entry's RW suffix.
    #[inline]
    pub(crate) fn try_protect_compact_anon(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
    ) -> Option<AxResult> {
        let s = start.as_usize();
        let end = s.checked_add(size)?;
        let idx = self.compact.find_idx(s)?;
        let e = &mut self.compact.entries[idx];
        // A resident mapping must go through normal PTE permission updates.
        if e.dirty || size == 0 || !start.is_aligned_4k() {
            return None;
        }
        if s > e.start
            && end == e.end
            && e.guard_end == 0
            && e.flags == MappingFlags::USER
            && flags == (MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER)
        {
            anon_fault_disarm();
            e.guard_end = s;
            e.flags = flags;
            self.compact.last = idx;
            return Some(Ok(()));
        }
        if s == e.start && end == e.end && e.guard_end == 0 {
            anon_fault_disarm();
            e.flags = flags;
            self.compact.last = idx;
            return Some(Ok(()));
        }
        None
    }

    // Never reclaim more than 64 pages in one IRQ-off syscall. Check
    // sparsity while holding the address space lock. If more than one
    // window is required, fall back before editing the first PTE.
    #[inline]
    fn try_discard_compact_irq(
        &mut self,
        start: VirtAddr,
        end: VirtAddr,
        dirty: bool,
    ) -> Option<AxResult> {
        const WINDOW: usize = 64 * PAGE_SIZE_4K;
        let mut range = VirtAddrRange::new(start, end);
        if dirty && range.size() > WINDOW {
            if let Some((first, run_end)) = self.pt.next_occupied_run(start, end) {
                range.start = first;
                if end - first > WINDOW {
                    range.end = first + WINDOW;
                    if run_end > range.end || self.pt.next_occupied_run(range.end, end).is_some() {
                        return None;
                    }
                }
            } else {
                range.start = end;
            }
        }
        anon_fault_disarm();
        if !dirty || range.is_empty() {
            return Some(Ok(()));
        }
        Some(backend::cow::CowBackend::discard_small_anon_range(
            range,
            &mut self.pt.cursor(),
        ))
    }

    // Teardown only. Compact mappings have 4 KiB pages. Limit scratch space and
    // complete each shootdown before returning those frames to the allocator.
    fn discard_compact_pages(
        mut range: VirtAddrRange,
        cursor: &mut axhal::paging::PageTableCursor,
    ) -> AxResult {
        const WINDOW: usize = 64 * PAGE_SIZE_4K;
        while range.size() > WINDOW {
            let next = range.start + WINDOW;
            backend::cow::CowBackend::discard_small_anon_range(
                VirtAddrRange::new(range.start, next),
                cursor,
            )?;
            range = VirtAddrRange::new(next, range.end);
        }
        backend::cow::CowBackend::discard_small_anon_range(range, cursor)
    }

    /// Authoritative `madvise(MADV_DONTNEED)` for a `CompactAnon` entry.
    /// Reclaims any resident pages without materializing into `self.areas`.
    #[inline]
    pub(crate) fn try_discard_compact_anon(
        &mut self,
        start: VirtAddr,
        size: usize,
    ) -> Option<AxResult> {
        let s = start.as_usize();
        let end = s.checked_add(size)?;
        let idx = self.compact.find_idx(s)?;
        let e = self.compact.entries[idx];
        if end > e.end {
            return None;
        }
        if !start.is_aligned_4k() {
            return None;
        }
        let res = self.try_discard_compact_irq(start, VirtAddr::from(end), e.dirty)?;
        if res.is_ok() && s == e.start && end == e.end {
            self.compact.entries[idx].dirty = false;
        }
        self.compact.last = idx;
        Some(res)
    }

    /// Authoritative `munmap` for an exact `CompactAnon` entry.
    #[inline]
    pub(crate) fn try_unmap_compact_anon(
        &mut self,
        start: VirtAddr,
        size: usize,
    ) -> Option<AxResult> {
        let s = start.as_usize();
        let end = s.checked_add(size)?;
        let idx = self.compact.find_idx(s)?;
        let e = self.compact.entries[idx];
        if e.start != s || e.end != end {
            return None;
        }
        let res = self.try_discard_compact_irq(start, VirtAddr::from(end), e.dirty)?;
        if res.is_err() {
            return Some(res);
        }
        self.compact.entries.remove(idx);
        self.compact.last = idx.saturating_sub(1);
        // An exact removal adjoining the reserved free tail leaves one
        // contiguous gap. Never extend across padding, a failed unmap,
        // a newly installed mapping or a still-live compact neighbour.
        if end == self.compact.gap_start && end <= self.compact.gap_end {
            self.compact.gap_start = s;
        }
        self.mmap_hint = self.mmap_hint.min(start);
        if self.last_anon_fault >= start && self.last_anon_fault < VirtAddr::from(end) {
            self.last_anon_fault = VirtAddr::from(0);
            self.anon_fault_streak = 0;
        }
        #[cfg(target_arch = "loongarch64")]
        if self.last_group_fault >= start && self.last_group_fault < VirtAddr::from(end) {
            self.last_group_fault = VirtAddr::from(0);
            self.scattered_writes = 0;
        }
        Some(res)
    }

    /// Authoritative single-page fault handler for `CompactAnon` entries.
    #[inline]
    fn try_fault_compact_anon(
        &mut self,
        vaddr: VirtAddr,
        access: PageFaultFlags,
    ) -> Option<bool> {
        let va = vaddr.as_usize();
        let idx = self.compact.find_idx(va)?;
        let e = self.compact.entries[idx];
        if va < e.guard_end || !e.flags.contains(access) {
            return Some(false);
        }
        let write = access.contains(MappingFlags::WRITE);
        if !write {
            return None;
        }
        let page = vaddr.align_down_4k();
        #[cfg(target_arch = "riscv64")]
        let ok = try_install_from_fast_slot_rv(page, false)
            || backend::cow::CowBackend::try_single_write(page, e.flags, &mut self.pt);
        #[cfg(not(target_arch = "riscv64"))]
        let ok = backend::cow::CowBackend::try_single_write(page, e.flags, &mut self.pt);
        if !ok {
            return None;
        }
        self.compact.entries[idx].dirty = true;
        self.compact.last = idx;
        crate::profile::inc_pf_anon();
        self.last_anon_fault = page;
        self.anon_fault_streak = 0;
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        {
            let eff_start = VirtAddr::from(e.start.max(e.guard_end));
            self.arm_anon_fault_fast(page, eff_start, VirtAddr::from(e.end), e.flags);
        }
        Some(true)
    }

    /// Continue unhinted mmap searches near the last usable gap. Fall back
    /// to the full range if the tail cannot accommodate the request.
    /// Avoids materializing `self.compact` unless a candidate actually overlaps.
    pub fn find_mmap_area(
        &mut self,
        hint: VirtAddr,
        size: usize,
        align: usize,
    ) -> Option<VirtAddr> {
        let unhinted = hint.as_usize() == 0;
        let mut start = if unhinted { self.mmap_hint } else { hint };
        for _ in 0..2 {
            let mut probe = start;
            for _ in 0..8 {
                let candidate = self
                    .find_free_area(probe, size, self.va_range, align)?;
                let cs = candidate.as_usize();
                let Some(ce) = cs.checked_add(size) else { break };
                if self.compact.gap_disjoint(cs, ce) {
                    if unhinted {
                        self.mmap_hint = candidate;
                    }
                    return Some(candidate);
                }
                // Advance past the overlapping compact entry without materializing.
                let idx = self.compact.entries.partition_point(|e| e.end <= cs);
                let next = (self.compact.entries[idx].end + (align - 1)) & !(align - 1);
                if next <= probe.as_usize() {
                    break;
                }
                probe = VirtAddr::from(next);
            }
            if start == self.base() {
                break;
            }
            start = self.base();
        }
        let _ = self.materialize_compact_all();
        let start = if unhinted { self.mmap_hint } else { hint };
        let address = self
            .find_free_area(start, size, self.va_range, align)
            .or_else(|| self.find_free_area(self.base(), size, self.va_range, align))?;
        if unhinted {
            self.mmap_hint = address;
        }
        Some(address)
    }

    /// Limit IRQ-off placement scans to short VMA trees.
    pub(crate) fn short_mmap_scan(&self) -> bool {
        self.areas.len() <= 128
    }

    /// Fast single-check guard-prefix fold for `mprotect` on a freshly mapped
    /// anonymous 4K VMA (e.g. musl thread stack RW suffix).
    /// Returns `None` without side effects if the range does not match.
    pub(crate) fn try_protect_simple_anon(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
    ) -> Option<AxResult> {
        let fresh = self.fresh_anon?;
        if size == 0
            || size > 64 * PAGE_SIZE_4K
            || !start.is_aligned_4k()
            || start <= fresh.start
            || start.checked_add(size) != Some(fresh.end)
            || flags != (MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER)
        {
            return None;
        }
        let area = self.areas.find(fresh.start)?;
        if area.start() != fresh.start
            || area.end() != fresh.end
            || area.flags() != MappingFlags::USER
            || area.size() >= PageSize::Size2M as usize
        {
            return None;
        }
        let Backend::Cow(cow) = area.backend() else { return None };
        if !cow.is_anonymous() || cow.page_size() != PageSize::Size4K || cow.guard_end() != 0 {
            return None;
        }
        anon_fault_disarm();
        cow.set_guard_end(start.as_usize());
        self.guard_vma_count += 1;
        let res = self
            .areas
            .protect_meta_only(fresh.start, fresh.size(), |_| Some(flags))
            .map_err(Into::into);
        Some(res)
    }

    /// Fast single-lookup unmap for an exact whole small anonymous 4K VMA
    /// (e.g. a 140 KiB musl thread stack with optional guard prefix).
    /// Returns `None` without side effects if the range does not match.
    pub(crate) fn try_unmap_simple_anon(&mut self, start: VirtAddr, size: usize) -> Option<AxResult> {
        if size == 0 || size > 64 * PAGE_SIZE_4K || !start.is_aligned_4k() {
            return None;
        }
        let area = self.areas.find(start)?;
        let Backend::Cow(cow) = area.backend() else { return None };
        if area.size() >= PageSize::Size2M as usize
            || area.start() != start
            || size != area.size()
            || !cow.is_anonymous()
            || cow.page_size() != PageSize::Size4K
        {
            return None;
        }
        let has_guard = cow.guard_end() != 0;
        anon_fault_disarm();
        let end = start + size;
        self.invalidate_fresh(start, end);
        if has_guard {
            self.guard_vma_count = self.guard_vma_count.saturating_sub(1);
        }
        let res = self.areas.unmap(start, size, &mut self.pt).map_err(Into::into);
        self.mmap_hint = self.mmap_hint.min(start);
        if start.as_usize() < self.heap_writes.start + self.heap_writes.len
            && end.as_usize() > self.heap_writes.start
        {
            self.heap_writes = HeapWrites::default();
        }
        #[cfg(target_arch = "riscv64")]
        if self.brk_probe >= start && self.brk_probe < end {
            self.brk_probe = VirtAddr::from(0);
            self.brk_prefetch_left = 0;
        }
        if self.last_anon_fault >= start && self.last_anon_fault < end {
            self.last_anon_fault = VirtAddr::from(0);
            self.anon_fault_streak = 0;
        }
        #[cfg(target_arch = "loongarch64")]
        if self.last_group_fault >= start && self.last_group_fault < end {
            self.last_group_fault = VirtAddr::from(0);
            self.scattered_writes = 0;
        }
        Some(res)
    }

    /// One base-page anonymous mapping, no THP demotion, file callbacks,
    /// VMA split or unbounded frame release under the interrupt guard.
    pub(crate) fn simple_anon_edit(&self, start: VirtAddr, size: usize, discard: bool) -> bool {
        if size == 0 || size > 64 * PAGE_SIZE_4K || !start.is_aligned_4k() { return false; }
        let Some(area) = self.areas.find(start) else { return false; };
        area.size() < PageSize::Size2M as usize
            && (if discard { size <= area.end() - start } else { size == area.end() - start })
            && matches!(area.backend(), Backend::Cow(cow)
                if cow.is_anonymous() && cow.page_size() == PageSize::Size4K)
    }

    // Larger MADV_DONTNEED spans can have an untouched prefix. Check at
    // most 128 entries without editing a PTE. Keep the same limit of 64
    // slots for actual IRQ-off reclamation. Refusal is side-effect free.
    pub(crate) fn try_sparse_anon_discard(
        &mut self, start: VirtAddr, size: usize,
    ) -> Option<AxResult<()>> {
        if size > 128 * PAGE_SIZE_4K || self.validate_region(start, size).is_err() {
            return None;
        }
        let area = self.areas.find(start)?;
        if area.size() >= PageSize::Size2M as usize {
            return None;
        }
        let Backend::Cow(cow) = area.backend() else { return None };
        if !cow.is_anonymous() || cow.page_size() != PageSize::Size4K {
            return None;
        }
        let end = start + size;
        if end > area.end() {
            // A reused stack may discard an untouched prefix spanning a
            // guard and a writable mapping. Prove both VMAs cover the range
            // before skipping the ordinary walker (holes must fail with ENOMEM).
            let next = self.areas.find(area.end())?;
            if next.start() != area.end() || end > next.end()
                || next.size() >= PageSize::Size2M as usize
                || !matches!(next.backend(), Backend::Cow(c)
                    if c.is_anonymous() && c.page_size() == PageSize::Size4K)
            {
                return None;
            }
            // Never edit across a protection boundary here. A single
            // occupied slot, even a PROT_NONE one, requires normal discard.
            return self.pt.next_occupied_run(start, end).is_none().then_some(Ok(()));
        }
        // The caller keeps the address space locked across both walks.
        // This includes non-present PTEs that may carry software state.
        let Some((first, _)) = self.pt.next_occupied_run(start, end) else {
            return Some(Ok(()));
        };
        if end - first > 64 * PAGE_SIZE_4K {
            return None;
        }
        anon_fault_disarm();
        Some(cow.discard(VirtAddrRange::new(first, end), &mut self.pt.cursor()))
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
        self.compact.invalidate_gap();
        self.materialize_compact_in_range(start_vaddr, start_vaddr + size)?;
        let area = MemoryArea::new(start_vaddr, size, flags, Backend::new_linear(offset));
        self.areas.map(area, &mut self.pt, false)?;
        self.invalidate_fresh(start_vaddr, start_vaddr + size);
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
        anon_fault_disarm();
        self.validate_region(start, size)?;
        let is_fresh_anon = !populate
            && matches!(
                &backend,
                Backend::Cow(cow) if cow.is_anonymous() && cow.page_size() == PageSize::Size4K
            );

        self.compact.invalidate_gap();
        self.materialize_compact_in_range(start, start + size)?;
        let area = MemoryArea::new(start, size, flags, backend);
        self.areas.map(area, &mut self.pt, false)?;
        if self.mmap_hint == start {
            self.mmap_hint = start + size;
        }
        if populate {
            self.invalidate_fresh(start, start + size);
            self.populate_area(start, size, flags)?;
        } else if is_fresh_anon {
            self.fresh_anon = Some(VirtAddrRange::from_start_size(start, size));
        } else {
            self.invalidate_fresh(start, start + size);
        }
        Ok(())
    }

    /// Pre-maps already-resident read-only file pages for a newly created COW or shared file area.
    pub fn prefault_ro_file(&mut self, start: VirtAddr, size: usize, flags: MappingFlags) {
        let Some(area) = self.areas.find(start) else {
            return;
        };
        if flags.contains(MappingFlags::WRITE) {
            return;
        }
        let end = (start + size).min(area.end());
        if end <= start {
            return;
        }
        match area.backend() {
            Backend::Cow(cow) if cow.has_snapshots() => {
                let count = (end - start) / PAGE_SIZE_4K;
                if count != 0 {
                    cow.map_ro_file_followers::<true>(start, count, flags, &mut self.pt.cursor());
                }
            }
            Backend::File(file) => {
                file.prefault_resident(VirtAddrRange::new(start, end), flags, &mut self.pt.cursor());
            }
            _ => {}
        }
    }

    /// Fast ID-keyed check against immutable `CowFrames` batches. A hit skips
    /// both `areas.find()` and the 32-frame linear comparison while remaining
    /// invalidated whenever `pt.verified_epoch()` advances on any cursor edit.
    pub(super) fn matches_staged_id(
        &mut self, batch_id: u64, start: VirtAddr, frames: &[usize], rx: bool,
    ) -> bool {
        let addr = start.as_usize();
        let count = frames.len();
        let epoch = self.pt.verified_epoch();
        // The length of a slice of machine words always fits in one fewer
        // bit. Keep the direction in the low bit, with no padding per slot.
        let count_dir = (count << 1) | usize::from(rx);
        let idx = ((addr >> 12) ^ (batch_id as usize) ^ (rx as usize)) & 15;
        if batch_id != 0 {
            let (va, id, key, ep) = self.staged_id_cache[idx];
            if ep == epoch && id == batch_id && va == addr && key == count_dir {
                return true;
            }
        }
        if !self.matches_staged(start, frames, rx) {
            return false;
        }
        if batch_id != 0 && self.pt.is_private_leaf_4k(start, count) {
            self.staged_id_cache[idx] = (addr, batch_id, count_dir, epoch);
        }
        true
    }

    /// A queued batch is only a hint. Always check the current VMA and
    /// validate PTEs under the address-space lock. A writable VMA with read-only
    /// PTEs is required for a previously installed COW destination.
    pub(super) fn matches_staged(&mut self, start: VirtAddr, frames: &[usize], rx: bool) -> bool {
        let Some(area) = self.areas.find(start) else { return false };
        let access = MappingFlags::USER | MappingFlags::READ;
        if !area.flags().contains(access)
            || frames.len() > (area.end() - start) / PAGE_SIZE_4K
            || !matches!(area.backend(), Backend::Cow(cow) if cow.page_size() == PageSize::Size4K)
            || (rx && (!area.flags().contains(MappingFlags::WRITE)
                || area.flags().contains(MappingFlags::EXECUTE)))
        {
            return false;
        }
        self.pt.matches_readonly_4k(start, frames)
    }

    /// Stage resident private 4K COW pages in `[va, va + len)` as read-only
    /// shared frames for zero-copy loopback transmission. Returns covered bytes.
    pub fn stage_tx_pages(&mut self, va: usize, len: usize, out: &mut alloc::vec::Vec<usize>) -> usize {
        if len == 0 {
            return 0;
        }
        let page_start = VirtAddr::from(va).align_down_4k();
        let Some(area) = self.areas.find(page_start) else {
            return 0;
        };
        if !matches!(area.backend(), Backend::Cow(cow) if cow.page_size() == PageSize::Size4K)
            || !area.flags().contains(MappingFlags::READ)
        {
            return 0;
        }
        let page_end = VirtAddr::from(va + len).align_up_4k().min(area.end());
        let max_end = page_start + 33 * PAGE_SIZE_4K;
        let end = page_end.min(max_end);
        out.reserve_exact((end - page_start) / PAGE_SIZE_4K);
        // Do not switch to a sibling using a stale writable translation
        // before the cursor has flushed all the write protections.
        let _guard = kernel_guard::NoPreempt::new();
        let mut pt = self.pt.cursor();
        pt.update_present_4k(page_start, end, |frame, flags| {
            if !flags.contains(MappingFlags::USER | MappingFlags::READ) {
                return None;
            }
            backend::cow::share_frame(frame).ok()?;
            out.push(frame.as_usize());
            Some((frame, flags - MappingFlags::WRITE))
        });
        if out.is_empty() {
            0
        } else {
            ((page_start.as_usize() + out.len() * PAGE_SIZE_4K) - va).min(len)
        }
    }

    /// Replace a prefix of resident private pages with read-only COW mappings.
    /// Returns the number of complete pages installed.
    ///
    /// # Safety
    /// Each source must be a whole kernel direct-mapped 4 KiB COW frame
    /// pinned by an immutable staged TX reference until this call returns.
    pub(super) unsafe fn map_staged_rx(&mut self, start: VirtAddr, pages: &[&[u8]]) -> usize {
        if !axtask::SINGLE_CPU || !start.is_aligned_4k() || pages.len() > 33 {
            return 0;
        }
        let Some(area) = self.areas.find(start) else { return 0 };
        let access = MappingFlags::USER | MappingFlags::READ | MappingFlags::WRITE;
        if !area.flags().contains(access) || area.flags().contains(MappingFlags::EXECUTE)
            || !matches!(area.backend(), Backend::Cow(cow) if cow.page_size() == PageSize::Size4K)
        {
            return 0;
        }
        let limit = (area.end() - start) / PAGE_SIZE_4K;
        let flags = area.flags() - MappingFlags::WRITE;
        let _guard = kernel_guard::NoPreempt::new();
        let mut pt = self.pt.cursor();
        let mut retired = [PhysAddr::from(0usize); 33];
        let mut changed = 0;
        let mut done = 0;
        let end = start + pages.len().min(limit) * PAGE_SIZE_4K;
        pt.update_present_4k(start, end, |old, perm| {
            if !perm.contains(MappingFlags::USER | MappingFlags::READ) {
                return None;
            }
            let next = axhal::mem::virt_to_phys(VirtAddr::from(pages[done].as_ptr().addr()));
            if old != next {
                // The destination owns a reference independent of the queue.
                backend::cow::share_frame(next).ok()?;
                retired[changed] = old;
                changed += 1;
            } else if perm.contains(MappingFlags::WRITE) {
                return None;
            }
            done += 1;
            Some((next, if old == next { perm } else { flags }))
        });
        // Fence the entire batch before recycling any displaced frame.
        drop(pt);
        for &old in &retired[..changed] {
            backend::cow::release_frame(old, PageSize::Size4K);
        }
        done
    }

    /// Release one staged COW 4K frame.
    pub fn release_tx_frame(pa: PhysAddr) {
        backend::cow::release_frame(pa, PageSize::Size4K);
    }

    // Some allocators write a boundary tag at every new heap top. After a
    // demand write there, try one page per adjacent growth for a bounded
    // window. A reservation-only stream cannot renew its own window.
    #[cfg(target_arch = "riscv64")]
    #[inline]
    fn prefault_brk_tail(&mut self, start: VirtAddr, size: usize, flags: MappingFlags) {
        debug_assert!(!axhal::asm::irqs_enabled());
        let page = start + (size - PAGE_SIZE_4K);
        let previous = core::mem::replace(&mut self.brk_probe, page);
        if previous + PAGE_SIZE_4K != start {
            self.brk_prefetch_left = 0;
            return;
        }
        // Leave the final tail of each window demand-paged. A real store
        // may be handled entirely by trap.S without calling note_anon_run.
        // For single-page growth the preceding tail is then a cheap probe:
        // it must be writable before we admit another bounded window.
        let probe = self.brk_prefetch_left == 0;
        if probe {
            if size != PAGE_SIZE_4K { return; }
        } else {
            self.brk_prefetch_left -= 1;
            if self.brk_prefetch_left == 0 { return; }
        }

        // Never refill on a probe miss. An unavailable hint or empty ring
        // just leaves the new page for the normal demand-fault path.
        if try_install_from_fast_slot_rv(page, probe)
            || (!probe && backend::cow::CowBackend::try_single_write(page, flags, &mut self.pt))
        {
            if probe { self.brk_prefetch_left = 16; }
            crate::profile::inc_pf_anon();
            self.last_anon_fault = page;
            self.anon_fault_streak = 0;
        }
    }

    /// Expand an anonymous 4K heap mapping, extending the adjacent heap VMA
    /// in-place when flags match to avoid VMA fragmentation across `brk` calls.
    pub fn map_brk<const NOWAIT: bool>(&mut self, start: VirtAddr, size: usize, flags: MappingFlags) -> AxResult {
        if !NOWAIT {
            self.validate_region(start, size)?;
        }
        // The last compact VMA may be gone while its free gap is still cached.
        let s = start.as_usize();
        let e = s + size;
        if s < self.compact.gap_end && e > self.compact.gap_start {
            self.compact.invalidate_gap();
        }
        if !self.compact.gap_disjoint(s, e) {
            self.materialize_compact_in_range(start, start + size)?;
        }

        if self.areas.try_extend_prev(start, size, |prev| {
            prev.flags() == flags
                && matches!(
                    prev.backend(),
                    Backend::Cow(cow) if cow.is_anonymous() && cow.page_size() == PageSize::Size4K
                )
        })? {
            if NOWAIT && axtask::SINGLE_CPU && flags.contains(MappingFlags::WRITE) {
                extend_anon_fault_fast(start, size);
            }
            #[cfg(target_arch = "riscv64")]
            if NOWAIT && axtask::SINGLE_CPU && size < PageSize::Size2M as usize
                && flags.contains(MappingFlags::WRITE)
            {
                self.prefault_brk_tail(start, size, flags);
            }
            if NOWAIT && axtask::SINGLE_CPU && (2 * PAGE_SIZE_4K..=64 * PAGE_SIZE_4K).contains(&size)
                && flags.contains(MappingFlags::WRITE)
            {
                let mut mask = self.heap_writes.extend(start.as_usize(), size);
                if mask != 0 && !axtask::future::has_realtime_timer() {
                    // Each probe checks the existing leaf for vacancy and
                    // only consumes an already detached frame. Limit the
                    // entire window to 16 speculative pages, then retrain.
                    while mask != 0 {
                        let page = start + mask.trailing_zeros() as usize * PAGE_SIZE_4K;
                        #[cfg(target_arch = "riscv64")]
                        let ok = try_install_from_fast_slot_rv(page, false)
                            || backend::cow::CowBackend::try_single_write(page, flags, &mut self.pt);
                        #[cfg(not(target_arch = "riscv64"))]
                        let ok = backend::cow::CowBackend::try_single_write(page, flags, &mut self.pt);
                        if !ok {
                            break;
                        }
                        crate::profile::inc_pf_anon();
                        mask &= mask - 1;
                    }
                }
            }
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
        self.invalidate_fresh(start, end);
        self.materialize_guards_in_range(start, end)?;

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
            // Neither boundary needs splitting in a small base-page VMA.
            // Avoid displacing the cached VMA with its exclusive neighbour.
            if edge == start && size <= area.end() - start
                && area.size() < PageSize::Size2M as usize
                && area.backend().page_size() == PageSize::Size4K
            {
                return Ok(());
            }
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
        anon_fault_disarm();
        self.validate_region(start, size)?;
        self.invalidate_fresh(start, start + size);
        self.materialize_compact_in_range(start, start + size)?;
        self.materialize_guards_in_range(start, start + size)?;
        // The same containment proof as prepare_edges: both boundaries
        // lie in a single base-page VMA too small to hold a complete THP.
        if size != 0 && let Some(area) = self.areas.find(start)
            && size <= area.end() - start && area.size() < PageSize::Size2M as usize
            && area.backend().page_size() == PageSize::Size4K
            && let Backend::Cow(cow) = area.backend()
        {
            return cow.discard(VirtAddrRange::new(start, start + size), &mut self.pt.cursor());
        }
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
        anon_fault_disarm();
        self.validate_region(start, size)?;
        self.invalidate_fresh(start, start + size);
        self.materialize_compact_in_range(start, start + size)?;
        if self.guard_vma_count != 0 {
            if let Some(area) = self.areas.find(start)
                && area.start() == start
                && area.size() == size
            {
                if let Backend::Cow(cow) = area.backend()
                    && cow.guard_end() != 0
                {
                    self.guard_vma_count = self.guard_vma_count.saturating_sub(1);
                }
            } else {
                self.materialize_guards_in_range(start, start + size)?;
            }
        }

        self.prepare_edges(start, size, None)?;
        self.areas.unmap(start, size, &mut self.pt)?;
        self.mmap_hint = self.mmap_hint.min(start);
        if start.as_usize() < self.heap_writes.start + self.heap_writes.len
            && (start + size).as_usize() > self.heap_writes.start
        {
            self.heap_writes = HeapWrites::default();
        }
        #[cfg(target_arch = "riscv64")]
        if self.brk_probe >= start && self.brk_probe < start + size {
            self.brk_probe = VirtAddr::from(0);
            self.brk_prefetch_left = 0;
        }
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
    // Query a user-writable mapping, returning the exact physical address
    // and bytes remaining within the mapped page.
    pub fn query_user_writable(&self, vaddr: VirtAddr) -> Option<(axhal::mem::PhysAddr, usize)> {
        let (paddr, flags, page_size) = self.pt.query(vaddr).ok()?;
        if !flags.contains(MappingFlags::USER | MappingFlags::WRITE) {
            return None;
        }
        let off = page_size.align_offset(vaddr.as_usize());
        Some((paddr, (page_size as usize) - off))
    }

    /// Visit contiguous present 4 KiB user-writable physical runs covering
    /// `[start, start + len)` in a single leaf-table traversal.
    pub fn visit_user_writable_4k_runs(
        &mut self,
        start: VirtAddr,
        len: usize,
        visit: impl FnMut(PhysAddr, usize) -> bool,
    ) -> bool {
        self.pt
            .cursor()
            .visit_user_writable_4k_runs(start, start + len, visit)
    }

    /// Check that `[start, end)` is completely covered by contiguous private
    /// writable 4 KiB COW VMAs (regular `areas` or `compact` anonymous entries).
    /// Returns `Some(all_anonymous)` on success.
    #[inline]
    fn covers_private_cow_4k(&self, start: VirtAddr, end: VirtAddr) -> Option<bool> {
        let mut cur = start;
        let mut all_anon = true;
        while cur < end {
            if let Some(area) = self.areas.find(cur) {
                let next = area.end().min(end);
                if next <= cur
                    || !area.flags().contains(MappingFlags::USER | MappingFlags::READ | MappingFlags::WRITE)
                {
                    return None;
                }
                match area.backend() {
                    Backend::Cow(cow) if cow.page_size() == PageSize::Size4K => {
                        if !cow.is_anonymous() {
                            all_anon = false;
                        }
                    }
                    _ => return None,
                }
                cur = next;
            } else if !self.compact.is_empty()
                && let Some(idx) = self.compact.find_idx(cur.as_usize())
            {
                let e = &self.compact.entries[idx];
                if cur.as_usize() < e.guard_end
                    || !e.flags.contains(MappingFlags::USER | MappingFlags::READ | MappingFlags::WRITE)
                {
                    return None;
                }
                let next = VirtAddr::from(e.end).min(end);
                if next <= cur {
                    return None;
                }
                cur = next;
            } else {
                return None;
            }
        }
        Some(all_anon)
    }

    /// Write-protect a range of private 4 KiB COW pages and record
    /// their exact raw PTE values and `'static` frame counter addresses.
    pub fn arm_readonly_private_4k(
        &mut self,
        start: VirtAddr,
        pages: usize,
        out_raw: &mut [u64],
        out_ctrs: &mut [usize],
    ) -> bool {
        if pages == 0 || pages > out_raw.len() || pages > out_ctrs.len() || !start.is_aligned_4k() {
            return false;
        }
        let end = start + pages * PAGE_SIZE_4K;
        let Some(all_anon) = self.covers_private_cow_4k(start, end) else {
            return false;
        };
        if !all_anon {
            // For file-backed MAP_PRIVATE COW VMAs, only arm frames that are
            // currently writable so page-cache / shared-zero frames can never
            // be mistaken for private COW frames via `frame_counter == 0`.
            let mut cur = start;
            while cur < end {
                if let Some(area) = self.areas.find(cur) {
                    let next = area.end().min(end);
                    if matches!(area.backend(), Backend::Cow(cow) if !cow.is_anonymous()) {
                        let mut p = cur;
                        while p < next {
                            if self.query_user_writable(p).is_none() {
                                return false;
                            }
                            p += PAGE_SIZE_4K;
                        }
                    }
                    cur = next;
                } else if !self.compact.is_empty()
                    && let Some(idx) = self.compact.find_idx(cur.as_usize())
                {
                    cur = VirtAddr::from(self.compact.entries[idx].end).min(end);
                } else {
                    return false;
                }
            }
        }
        let _guard = kernel_guard::NoPreempt::new();
        let mut pt = self.pt.cursor();
        let count = pt.arm_exact_ro_4k(
            start,
            end,
            &mut out_raw[..pages],
            &mut out_ctrs[..pages],
            backend::cow::is_private_frame,
        );
        if count != pages {
            return false;
        }
        for slot in &mut out_ctrs[..pages] {
            *slot = backend::cow::frame_counter_addr(PhysAddr::from(*slot));
        }
        true
    }

    /// Verify that `[start, start + expected_raw.len() * 4K)` still belongs to
    /// contiguous private writable 4 KiB COW VMAs and every page matches its
    /// exact armed raw PTE word and unshared `'static` frame counter.
    pub fn verify_readonly_private_4k(
        &self,
        start: VirtAddr,
        expected_raw: &[u64],
        expected_ctrs: &[usize],
    ) -> bool {
        if expected_raw.is_empty()
            || expected_raw.len() != expected_ctrs.len()
            || !start.is_aligned_4k()
        {
            return false;
        }
        let end = start + expected_raw.len() * PAGE_SIZE_4K;
        if self.covers_private_cow_4k(start, end).is_none() {
            return false;
        }
        self.pt
            .matches_exact_raw_ro_4k(start, expected_raw, |idx| unsafe {
                // SAFETY: `expected_ctrs[idx]` came from `arm_readonly_private_4k`.
                backend::cow::is_private_counter_addr(expected_ctrs[idx])
            })
    }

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
        anon_fault_disarm();
        self.validate_region(start, size)?;
        self.materialize_compact_in_range(start, start + size)?;
        if size != 0
            && self.fresh_anon.is_some_and(|r| r.start <= start && start + size <= r.end)
        {
            let fresh = self.fresh_anon.unwrap();
            // P2: Keep a PROT_NONE guard prefix + RW stack suffix inside one
            // anonymous 4K VMA so mprotect avoids splitting the BTreeMap and
            // full-stack munmap stays on the fast single-VMA path.
            if start > fresh.start
                && start + size == fresh.end
                && flags == (MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER)
                && let Some(area) = self.areas.find(fresh.start)
                && area.start() == fresh.start
                && area.end() == fresh.end
                && area.flags() == MappingFlags::USER
                && let Backend::Cow(cow) = area.backend()
                && cow.is_anonymous()
                && cow.page_size() == PageSize::Size4K
                && cow.guard_end() == 0
            {
                cow.set_guard_end(start.as_usize());
                self.guard_vma_count += 1;
                self.areas
                    .protect_meta_only(fresh.start, fresh.size(), |_| Some(flags))?;
                return Ok(());
            }
            self.materialize_guards_in_range(start, start + size)?;
            self.areas
                .protect_meta_only(start, size, |old| (old != flags).then_some(flags))?;
            return Ok(());
        }
        // The generic mapping adapter cannot return the original file
        // permission error once it has split an area. Validate every
        // affected shared file before committing the first VMA change.
        if size != 0 && flags.intersects(MappingFlags::READ | MappingFlags::WRITE) {
            let end = start + size;
            let mut next = start;
            if let Some(first) = self.areas.find(start) {
                if let Backend::File(file) = first.backend() {
                    file.check_flags(flags)?;
                }
                next = first.end();
            }
            if next < end {
                for area in self.areas.iter_from(next) {
                    if area.start() >= end { break; }
                    if let Backend::File(file) = area.backend() {
                        file.check_flags(flags)?;
                    }
                }
            }
        }
        self.invalidate_fresh(start, start + size);
        self.materialize_guards_in_range(start, start + size)?;

        self.prepare_edges(start, size, Some(flags))?;
        self.areas
            .protect(start, size, |old| (old != flags).then_some(flags), &mut self.pt)?;

        Ok(())
    }

    /// Removes all mappings in the address space.
    pub fn clear(&mut self) {
        anon_fault_disarm();
        self.guard_vma_count = 0;
        self.compact.invalidate_gap();
        self.compact.last = 0;
        if !self.compact.entries.is_empty() {
            let entries = core::mem::take(&mut self.compact.entries);
            let mut cursor = self.pt.cursor();
            for e in entries {
                if e.dirty {
                    let _ = Self::discard_compact_pages(
                        VirtAddrRange::new(VirtAddr::from(e.start), VirtAddr::from(e.end)),
                        &mut cursor,
                    );
                }
            }
        }
        if !self.areas.is_empty() && axhal::cpu_num() == 1 {
            // COW unmap releases frames as it walks. Exclude user execution
            // on this CPU until the stale translations have been invalidated.
            let areas = core::mem::take(&mut self.areas);
            {
                let mut guard = kernel_guard::NoPreempt::new();
                let mut cursor = self.pt.cursor();
                cursor.request_root_flush();
                for area in areas.iter() {
                    let mut range = area.va_range();
                    let end = range.end;
                    while range.start < end {
                        if matches!(area.backend(), Backend::Cow(_) | Backend::File(_))
                            && area.backend().page_size() == PageSize::Size4K
                        {
                            range.end = edit_end(&mut cursor, range.start, end);
                        }
                        BackendOps::unmap(area.backend(), range, &mut cursor).unwrap();
                        range.start = range.end;
                        // An IRQ may have removed the last timer while the
                        // guard was held. Fence before allowing another task
                        // to use translations for frames we just released.
                        if axtask::future::rt_timer_due() || axtask::preempt_pending() {
                            cursor.flush();
                            drop(guard);
                            axtask::future::poll_rt_preempt();
                            guard = kernel_guard::NoPreempt::new();
                            cursor.request_root_flush();
                        }
                    }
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
        self.fresh_anon = None;
        self.mmap_hint = self.base();
        self.heap_writes = HeapWrites::default();
        #[cfg(target_arch = "riscv64")]
        {
            self.brk_probe = VirtAddr::from(0);
            self.brk_prefetch_left = 0;
        }
        self.last_anon_fault = VirtAddr::from(0);
        self.anon_fault_streak = 0;
        #[cfg(target_arch = "loongarch64")]
        {
            self.last_group_fault = VirtAddr::from(0);
            self.scattered_writes = 0;
        }
    }

    /// Typed user pointers need both the permission walk and populate_area
    /// to see the same VMAs. A compact anonymous mapping (e.g. a thread
    /// stack) may already have resident pages but no ordinary area yet.
    /// Expand only intersecting metadata, including any PROT_NONE prefix,
    /// before the caller checks the full range under this address-space lock.
    #[inline]
    pub(super) fn prepare_checked_range(&mut self, start: VirtAddr, size: usize) -> AxResult {
        if size == 0 || (self.compact.is_empty() && self.guard_vma_count == 0) {
            return Ok(());
        }
        if !self.contains_range(start, size) {
            return Err(AxError::BadAddress);
        }
        let end = start + size;
        if !self.compact.gap_disjoint(start.as_usize(), end.as_usize()) {
            anon_fault_disarm();
            self.materialize_compact_in_range(start, end)?;
        }
        self.materialize_guards_in_range(start, end)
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

    /// A single sparse write stays lazy. A sequential stream grows from
    /// four to thirty-two pages, without crossing an area boundary.
    /// On a large mapping a boundary-tag pair alone is weak evidence
    /// of a stream. Wait for a third adjacent fault before clustering.
    fn anon_window(&self, page: VirtAddr, start: VirtAddr, end: VirtAddr) -> (bool, usize) {
        let sequential = self.last_anon_fault >= start
            && self.last_anon_fault.as_usize() != 0
            && page == self.last_anon_fault + PAGE_SIZE_4K;
        let limit = if !sequential || (end - start > 256 * 1024 && self.anon_fault_streak == 0) {
            1
        } else {
            4 << self.anon_fault_streak.min(3)
        };
        (sequential, ((end - page) / PAGE_SIZE_4K).min(limit))
    }

    fn note_anon_run(&mut self, page: VirtAddr, n: usize, sequential: bool, write: bool) {
        #[cfg(target_arch = "riscv64")]
        if write && page == self.brk_probe {
            self.brk_prefetch_left = 16;
        }
        let offset = page.as_usize().wrapping_sub(self.heap_writes.start);
        if offset < self.heap_writes.len {
            if !write || n > 1 {
                self.heap_writes.observed = u64::MAX;
            } else {
                self.heap_writes.observed |= 1 << (offset / PAGE_SIZE_4K);
            }
        }
        self.last_anon_fault = page + (n - 1) * PAGE_SIZE_4K;
        self.anon_fault_streak = if sequential {
            self.anon_fault_streak.saturating_add(1)
        } else {
            0
        };
    }

    // Return the huge leaf base and the last page in the direction of travel.
    // The IRQ-off path must leave eligible faults for regular THP handling.
    #[inline]
    fn thp_plan(&self, page: VirtAddr, area: &MemoryArea<Backend>) -> Option<(VirtAddr, VirtAddr)> {
        const THP: usize = PageSize::Size2M as usize;
        let base = page.align_down(THP);
        if base < area.start() || area.end() - base < THP {
            return None;
        }
        let last = self.last_anon_fault;
        let crossing = last >= area.start() && last < area.end()
            && last.align_down(THP) != base
            && last.as_usize().abs_diff(page.as_usize()) <= 16 * PAGE_SIZE_4K;
        let aligned_start = page == area.start() && area.size().is_multiple_of(THP);
        let tail = if crossing && last > page { base } else { base + THP - PAGE_SIZE_4K };
        (area.size() <= 2 * THP || aligned_start || crossing).then_some((base, tail))
    }

    /// The caller holds the address space via try_lock and has not
    /// re-enabled interrupts since returning from the user trap.
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    #[inline]
    fn arm_anon_fault_fast(&mut self, page: VirtAddr, vma_start: VirtAddr, vma_end: VirtAddr, flags: MappingFlags) {
        if !axtask::SINGLE_CPU || axtask::future::has_realtime_timer() || !flags.contains(MappingFlags::WRITE) {
            anon_fault_disarm();
            return;
        }
        // Only arm for single-CPU 4K private anonymous writable regions
        // (skip huge-page-eligible spans unless already inside a leaf table).
        let Some((region, leaf_ptr, dirty_ptr, pte_flags)) = self.pt.leaf_hint_raw(page, flags) else {
            anon_fault_disarm();
            return;
        };
        const RING_CAP: usize = 128;
        static mut ANON_RING: [usize; RING_CAP] = [0; RING_CAP];
        let pt_root: usize;
        #[cfg(target_arch = "riscv64")]
        unsafe {
            core::arch::asm!("csrr {}, satp", out(reg) pt_root, options(nomem, nostack));
        }
        #[cfg(target_arch = "loongarch64")]
        unsafe {
            core::arch::asm!("csrrd {}, 0x19", out(reg) pt_root, options(nomem, nostack));
        }
        // SAFETY: SINGLE_CPU with interrupts disabled (try_fault_irq_off).
        unsafe {
            let ring_ptr = core::ptr::addr_of_mut!(ANON_RING) as *mut usize;
            let fast = &raw mut AXCPU_ANON_FAULT_FAST;
            let prev_root = core::ptr::read_volatile(&raw const (*fast).pt_root);
            if prev_root != pt_root {
                core::ptr::write_volatile(&raw mut (*fast).valid, 0);
                for i in 0..8 {
                    core::ptr::write_volatile(&raw mut (*fast).slots[i].region, usize::MAX);
                }
                core::ptr::write_volatile(&raw mut (*fast).pt_root, pt_root);
            }
            let mut len = core::ptr::read_volatile(&raw const (*fast).ring_len);
            if len == 0 {
                // This is a UP, IRQ-off refill of an empty ring. No consumer
                // can read a slot during the temporary direct-map view.
                len = refill_anon_ring(&mut *core::ptr::addr_of_mut!(ANON_RING));
                core::ptr::write_volatile(&raw mut (*fast).ring_ptr, ring_ptr as usize);
                core::ptr::write_volatile(&raw mut (*fast).ring_len, len);
            }
            if len == 0 {
                core::ptr::write_volatile(&raw mut (*fast).valid, 0);
                return;
            }
            let slot = &raw mut (*fast).slots[region & 7];
            // Interleaved stores in two VMAs can share one leaf. Keep
            // separate bounds: the gap may be unmapped or a stack guard.
            // Reuse only previously armed ranges under the very same root,
            // leaf and permissions. A disarm clears pt_root, causing all
            // slot regions to be invalidated above before any rearm.
            #[cfg(target_arch = "loongarch64")]
            {
                let same_leaf = (*slot).region == region
                    && (*slot).leaf_ptr == leaf_ptr
                    && (*slot).dirty_ptr == dirty_ptr
                    && (*slot).pte_flags == pte_flags;
                if !same_leaf {
                    (*slot).alt_start = 0;
                    (*slot).alt_end = 0;
                } else if (*slot).vma_start != vma_start.as_usize()
                    && ((*slot).vma_end <= vma_start.as_usize()
                        || vma_end.as_usize() <= (*slot).vma_start)
                {
                    (*slot).alt_start = (*slot).vma_start;
                    (*slot).alt_end = (*slot).vma_end;
                }
            }
            core::ptr::write_volatile(&raw mut (*slot).vma_start, vma_start.as_usize());
            core::ptr::write_volatile(&raw mut (*slot).vma_end, vma_end.as_usize());
            core::ptr::write_volatile(&raw mut (*slot).leaf_ptr, leaf_ptr);
            core::ptr::write_volatile(&raw mut (*slot).dirty_ptr, dirty_ptr);
            core::ptr::write_volatile(&raw mut (*slot).pte_flags, pte_flags);
            core::ptr::write_volatile(&raw mut (*slot).region, region);
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release);
            core::ptr::write_volatile(&raw mut (*fast).valid, 1);
        }
    }

    pub(crate) fn try_fault_irq_off(
        &mut self, vaddr: VirtAddr, access: PageFaultFlags,
        _irq: &kernel_guard::NoPreemptIrqSave,
    ) -> bool {
        if !self.compact.is_empty()
            && let Some(res) = self.try_fault_compact_anon(vaddr, access)
        {
            return res;
        }
        self.invalidate_fresh_addr(vaddr);
        let Some(area) = self.areas.find(vaddr) else { return false };
        let flags = area.flags();
        if !flags.contains(access) { return false; }
        if let Backend::File(file) = area.backend() {
            let page = vaddr.align_down_4k();
            let write = access == (MappingFlags::USER | MappingFlags::WRITE);
            // Keep execute faults and sequential read-ahead on the normal path.
            if !write && (access != (MappingFlags::USER | MappingFlags::READ)
                || self.next_file_fault == Some(page))
            {
                return false;
            }
            anon_fault_disarm();
            if !file.try_fault_resident(page, flags, write, &mut self.pt.cursor()) {
                return false;
            }
            if !write {
                self.file_window = 4;
                self.next_file_fault = Some(page + PAGE_SIZE_4K);
            }
            crate::profile::inc_pf_file();
            return true;
        }
        let (vma_start, vma_end) = (area.start(), area.end());
        let Backend::Cow(cow) = area.backend() else { return false };
        let guard_end = cow.guard_end();
        if vaddr.as_usize() < guard_end {
            return false;
        }
        let vma_start = VirtAddr::from(vma_start.as_usize().max(guard_end));
        let page = vaddr.align_down_4k();
        if cow.is_anonymous() && cow.page_size() == PageSize::Size4K {
            let write = access.contains(MappingFlags::WRITE);
            let stack = area.end().as_usize() == crate::config::USER_STACK_TOP;
            // Preserve huge-page admission and splitting on the regular path.
            if write && !stack && area.size() >= PageSize::Size2M as usize
                && (!cfg!(any(target_arch = "riscv64", target_arch = "loongarch64"))
                    || self.thp_plan(page, area).is_some())
            {
                return false;
            }
            let (sequential, limit) = self.anon_window(page, area.start(), area.end());
            // Match the regular LoongArch grouping policy after sparse
            // writes have disabled speculative 16 KiB translations.
            #[cfg(target_arch = "loongarch64")]
            let mut sparse_block = None;
            #[cfg(target_arch = "loongarch64")]
            let mut large_single = false;
            #[cfg(target_arch = "loongarch64")]
            let limit = if write {
                let base = page.align_down(16384usize);
                let full = base >= area.start() && base + 16384 <= area.end();
                if !stack && area.size() > 256 * 1024 && full {
                    // Keep the heap prefix and established streams on the
                    // grouped path. Two isolated stores are not a stream.
                    if limit > 1 || (area.start().as_usize() == crate::config::USER_HEAP_BASE
                            && base < area.start() + crate::config::USER_HEAP_SIZE)
                    {
                        return false;
                    }
                    large_single = true;
                    1
                } else if full
                    && (area.size() <= 256 * 1024 || stack
                        || area.start().as_usize() == crate::config::USER_HEAP_BASE)
                {
                    if !sequential && !stack && area.size() <= 256 * 1024
                        && area.start().as_usize() != crate::config::USER_HEAP_BASE
                        && self.scattered_writes >= 2 && self.last_group_fault.as_usize() != 0
                    {
                        // Already past the speculation limit. A mapped slot
                        // (including COW) still falls through to normal VM.
                        sparse_block = Some(base);
                        1
                    } else {
                        if page != base || self.scattered_writes >= 2 { return false; }
                        limit
                    }
                } else if page != base {
                    limit.min((base + 16384 - page) / PAGE_SIZE_4K)
                } else { limit }
            } else { limit };
            let n = if limit == 1 && write {
                usize::from(backend::cow::CowBackend::try_single_write(page, flags, &mut self.pt))
            } else {
                cow.try_anon_irq_off(page, limit.min(16), flags, access, &mut self.pt.cursor())
            };
            if n == 0 { return false; }
            #[cfg(feature = "profile")]
            if write && !stack { crate::profile::anon_write_fault(area.size()); }
            #[cfg(target_arch = "loongarch64")]
            if large_single {
                self.scattered_writes = 0;
                self.last_group_fault = page;
            } else if let Some(base) = sparse_block {
                if self.last_group_fault.align_down(16384usize) != base {
                    self.scattered_writes = self.scattered_writes.saturating_add(1);
                }
                self.last_group_fault = page;
            } else if write && n >= 4 {
                self.last_group_fault = page;
            }
            for _ in 0..n { crate::profile::inc_pf_anon(); }
            self.note_anon_run(page, n, sequential, write);
            #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
            if write && limit == 1 {
                self.arm_anon_fault_fast(page, vma_start, vma_end, flags);
            }
            return true;
        }
        if flags.contains(MappingFlags::WRITE) || !cow.has_snapshots() { return false; }
        match cow.try_has_compact_ws() {
            Some(true) => {
                let ok = cow.map_ro_file_followers::<true>(page, 1, flags, &mut self.pt.cursor()) != 0;
                if ok {
                    cow.try_record_ws_ro(page);
                }
                ok
            }
            None => false,
            Some(false) => {
                let count = (area.end() - page) / PAGE_SIZE_4K;
                cow.map_ro_file_followers::<true>(page, count, flags, &mut self.pt.cursor()) != 0
            }
        }
    }

    /// Handles a page fault at the given address.
    ///
    /// `access_flags` indicates the access type that caused the page fault.
    ///
    /// Returns `true` if the page fault is handled successfully (not a real
    /// fault).
    pub fn handle_page_fault(&mut self, vaddr: VirtAddr, access_flags: PageFaultFlags) -> bool {
        anon_fault_disarm();
        if !self.va_range.contains(vaddr) {
            return false;
        }
        if !self.compact.is_empty() && self.compact.find_idx(vaddr.as_usize()).is_some() {
            let _ = self.materialize_compact_in_range(vaddr, vaddr + PAGE_SIZE_4K);
        }
        self.invalidate_fresh_addr(vaddr);
        if let Some(area) = self.areas.find(vaddr) {
            let flags = area.flags();
            if flags.contains(access_flags) {
                if let Backend::Cow(cow) = area.backend()
                    && cow.is_anonymous()
                    && cow.page_size() == PageSize::Size4K
                {
                    if vaddr.as_usize() < cow.guard_end() {
                        return false;
                    }
                    let fault_page = vaddr.align_down_4k();
                    #[cfg(feature = "profile")]
                    if access_flags.contains(MappingFlags::WRITE)
                        && area.end().as_usize() != crate::config::USER_STACK_TOP
                    {
                        crate::profile::anon_write_fault(area.size());
                    }
                    let (sequential, max_pages) = self.anon_window(fault_page, area.start(), area.end());
                    const THP: usize = PageSize::Size2M as usize;
                    if area.size() >= THP && access_flags.contains(MappingFlags::WRITE)
                        && area.end().as_usize() != crate::config::USER_STACK_TOP
                        && let Some((base, tail)) = self.thp_plan(fault_page, area)
                        && cow.try_thp(base, flags, &mut self.pt.cursor())
                    {
                        self.last_anon_fault = tail;
                        self.anon_fault_streak = 2;
                        return true;
                    }
                    #[cfg(target_arch = "loongarch64")]
                    let max_pages = if access_flags.contains(MappingFlags::WRITE) {
                        const BLOCK: usize = 4 * PAGE_SIZE_4K;
                        let base = fault_page.align_down(BLOCK);
                        let full = base >= area.start() && base + BLOCK <= area.end();
                        let stack_top = area.end().as_usize() == crate::config::USER_STACK_TOP
                            && fault_page + PAGE_SIZE_4K == area.end();

                        // A ragged edge cannot form a large translation. Never
                        // allocate a whole physical block to fill just its tail.
                        let existing = if full { self.pt.query(fault_page).ok() } else { None };
                        // A protection fault on a shared leaf proves only this
                        // page is being written. Leave its neighbours shared.
                        // Reuse the translation already fetched by the planner.
                        if let Some((pa, perm, PageSize::Size4K)) = existing
                            && !perm.contains(MappingFlags::WRITE)
                        {
                            if let Err(err) = cow.handle_cow_fault(
                                fault_page, pa, PageSize::Size4K, flags, &mut self.pt.cursor(),
                            ) {
                                warn!("Failed to resolve COW for {vaddr:?} ({flags:?}): {err}");
                                return false;
                            }
                            crate::profile::inc_pf_cow();
                            self.note_anon_run(fault_page, 1, sequential, true);
                            return true;
                        }
                        let mapped = existing.is_some();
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
                            && (mapped || stack_top || heap_prefix || (same_pair && (compact || max_pages > 1))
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
                        } else if sequential && fault_page != base && max_pages < 8 {
                            max_pages.min((base + BLOCK - fault_page) / PAGE_SIZE_4K)
                        } else {
                            max_pages
                        }
                    } else {
                        max_pages
                    };
                    let populated = cow.populate_anon_batch(
                        fault_page,
                        max_pages,
                        flags,
                        access_flags,
                        &mut self.pt.cursor(),
                    );
                    return match populated {
                        Ok(0) => {
                            warn!("No pages populated for {vaddr:?} ({flags:?})");
                            false
                        }
                        Ok(n) => {
                            let replenish = axtask::SINGLE_CPU
                                && access_flags.contains(MappingFlags::WRITE)
                                && (cfg!(target_arch = "riscv64") || area.size() < THP)
                                && axhal::asm::irqs_enabled()
                                && !axtask::future::has_realtime_timer();
                            self.note_anon_run(fault_page, n, sequential, access_flags.contains(MappingFlags::WRITE));
                            if replenish { axalloc::global_allocator().prezero_after_fault(); }
                            true
                        }
                        Err(err) => {
                            warn!("Failed to populate pages for {vaddr:?} ({flags:?}): {err}");
                            false
                        }
                    };
                }
                let page_size = area.backend().page_size();
                if let Backend::Cow(cow) = area.backend()
                    && !flags.contains(MappingFlags::WRITE)
                    && cow.has_snapshots()
                    && !cow.has_compact_ws()
                {
                    let page = vaddr.align_down_4k();
                    let count = (area.end() - page) / PAGE_SIZE_4K;
                    if self.pt.query(page).is_err()
                        && cow.map_ro_file_followers::<false>(page, count, flags, &mut self.pt.cursor()) > 0
                    {
                        return true;
                    }
                }
                #[cfg(target_arch = "loongarch64")]
                if let Backend::Cow(cow) = area.backend()
                    && !flags.contains(MappingFlags::WRITE)
                    && !cow.has_compact_ws()
                    && page_size == PageSize::Size4K
                {
                    let base = VirtAddr::from(vaddr.as_usize() & !0x3fff);
                    if base >= area.start() && base + 16384 <= area.end()
                        && cow.prefault_elf_block(
                            base, flags, access_flags.contains(MappingFlags::USER), &mut self.pt.cursor(),
                        )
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
                        Backend::Cow(cow) if !flags.contains(MappingFlags::WRITE) && !cow.has_compact_ws() => {
                            let extra = if cow.has_snapshots() {
                                // The faulting page was cold. The rest of the window
                                // may still be present in the page cache.
                                let count = ((area.end() - first) / PAGE_SIZE_4K).min(63);
                                cow.map_ro_file_followers::<false>(first, count, flags, &mut self.pt.cursor())
                            } else if self.next_file_fault == Some(page) {
                                let count = ((area.end() - first) / PAGE_SIZE_4K)
                                    .min(self.file_window - 1);
                                let mapped = cow.map_ro_file_followers::<false>(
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
                        let record_ws = if n > 0 {
                            if let Backend::Cow(cow) = area.backend()
                                && cow.has_working_set()
                            {
                                cow.record_ws_fault(vaddr, flags);
                            }
                            true
                        } else {
                            false
                        };
                        if let Some(cb) = callback {
                            cb(self);
                        }
                        if !record_ws {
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
        anon_fault_disarm();
        self.fresh_anon = None;
        let _ = self.materialize_compact_all();
        let _ = self.materialize_guards_in_range(self.va_range.start, self.va_range.end);
        let new_aspace = Arc::new(Mutex::new(Self::new_empty(self.base(), self.size())?));

        let mut guard = new_aspace.lock();

        let mut self_modify = self.pt.cursor();
        let aspace = guard.deref_mut();
        let mut child_cursor = aspace.pt.cursor();
        for area in self.areas.iter() {
            if axtask::future::rt_timer_due() {
                self_modify.flush();
                axtask::future::poll_rt_preempt();
            }
            let new_backend = area.backend().clone_map(
                area.va_range(),
                area.flags(),
                &mut self_modify,
                &mut child_cursor,
                &new_aspace,
            )?;

            let new_area = MemoryArea::new(area.start(), area.size(), area.flags(), new_backend);
            if matches!(new_area.backend(), Backend::Cow(_)) {
                // clone_map installed exactly the parent's resident pages.
                // Replaying the file fault-around hook here could populate
                // cold pages that the parent never touched.
                aspace.areas.append_mapped(new_area)?;
            } else {
                drop(child_cursor);
                aspace.areas.map(new_area, &mut aspace.pt, false)?;
                child_cursor = aspace.pt.cursor();
            }
        }
        drop(child_cursor);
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
