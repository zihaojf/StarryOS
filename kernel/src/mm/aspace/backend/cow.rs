use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    slice,
    sync::atomic::{AtomicU32, Ordering},
};

use axalloc::{UsageKind, global_allocator};
use axerrno::{AxError, AxResult};
use axfs::FileBackend;
use axhal::{
    mem::phys_to_virt,
    paging::{MappingFlags, PageSize, PageTableCursor, PagingError},
};
use axsync::Mutex;
use smallvec::SmallVec;
use spin::Once;
use memory_addr::{MemoryAddr, PhysAddr, VirtAddr, VirtAddrRange};

use super::{
    AddrSpace, Backend, BackendOps, PopulateCallback, alloc_frame, dealloc_frame,
    pages_in,
};

// A private frame starts with one owner. Each counter counts only the extra
// owners; the last release therefore sees zero. Huge pages use their head PFN.
struct FrameCounters {
    first_pfn: usize,
    counts: Vec<AtomicU32>,
}

static FRAME_COUNTERS: Once<Vec<FrameCounters>> = Once::new();

pub(in crate::mm::aspace) fn init_frame_counters() -> AxResult {
    FRAME_COUNTERS.try_call_once(|| -> AxResult<_> {
        let ranges = axhal::mem::phys_ram_ranges();
        let mut banks = Vec::new();
        banks.try_reserve_exact(ranges.len()).map_err(|_| AxError::NoMemory)?;
        for &(base, size) in ranges {
            let first_pfn = base.div_ceil(4096);
            let pages = ((base + size) / 4096).saturating_sub(first_pfn);
            let mut counts = Vec::new();
            counts.try_reserve_exact(pages).map_err(|_| AxError::NoMemory)?;
            counts.resize_with(pages, || AtomicU32::new(0));
            banks.push(FrameCounters { first_pfn, counts });
        }
        Ok(banks)
    })?;
    Ok(())
}

#[inline]
fn frame_counter(frame: PhysAddr) -> &'static AtomicU32 {
    let pfn = frame.as_usize() >> 12;
    // LoongArch can have distinct low and high RAM banks with a large MMIO hole.
    FRAME_COUNTERS.get().unwrap().iter()
        .find_map(|bank| bank.counts.get(pfn.wrapping_sub(bank.first_pfn)))
        .expect("COW frame outside allocator RAM")
}

fn share_frame(frame: PhysAddr) -> AxResult {
    frame_counter(frame)
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
        .map(|_| ())
        .map_err(|_| AxError::NoMemory)
}

#[inline]
fn release_last_owner(frame: PhysAddr) -> bool {
    frame_counter(frame)
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
        .is_err()
}

fn release_frame(frame: PhysAddr, size: PageSize) {
    if release_last_owner(frame) {
        dealloc_frame(frame, size);
    }
}

// A permanent owner keeps the frame immutable even with a single mapped PTE.
static ZERO_FRAME: Once<PhysAddr> = Once::new();

fn acquire_zero_frame() -> AxResult<PhysAddr> {
    let frame = *ZERO_FRAME.try_call_once(|| alloc_frame(true, PageSize::Size4K))?;
    share_frame(frame)?;
    Ok(frame)
}

/// One immutable entry-page image per hot static ELF. Its owner uses the
/// same frame reference accounting as fork and mprotect.
pub(crate) struct ElfEntryPage {
    frame: PhysAddr,
    snapshot: (u64, u64, usize, usize),
}

impl ElfEntryPage {
    pub(crate) fn install(
        slot: &mut Option<Self>,
        source: (u64, u64),
        bytes: &[u8],
        within_page: usize,
        addr: VirtAddr,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult {
        debug_assert!(!flags.contains(MappingFlags::WRITE));
        let frame = Self::acquire(slot, source, bytes, within_page, || alloc_frame(true, PageSize::Size4K))?;
        if let Err(err) = pt.map(addr, frame, PageSize::Size4K, flags) {
            release_frame(frame, PageSize::Size4K);
            return Err(err.into());
        }
        Ok(())
    }
    fn acquire(slot: &mut Option<Self>, source: (u64, u64), bytes: &[u8], within_page: usize,
               allocate: impl FnOnce() -> AxResult<PhysAddr>) -> AxResult<PhysAddr> {
        let snapshot = (source.0, source.1, within_page, bytes.len());
        if slot.as_ref().is_none_or(|old| old.snapshot != snapshot) {
            let frame = allocate()?;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    phys_to_virt(frame).as_mut_ptr().add(within_page),
                    bytes.len(),
                );
            }
            *slot = Some(Self { frame, snapshot });
        }
        let frame = slot.as_ref().unwrap().frame;
        share_frame(frame)?;
        Ok(frame)
    }

}

impl Drop for ElfEntryPage {
    fn drop(&mut self) {
        release_frame(self.frame, PageSize::Size4K);
    }
}

/// Keep a bounded set of immutable, refcounted copies of resident ELF pages.
#[cfg(not(target_arch = "loongarch64"))]
pub(crate) type ElfPages = Arc<Mutex<BTreeMap<usize, Option<ElfEntryPage>>>>;

// Reserve the four physical slots together, even when faults or read-ahead
// supply individual pages out of order. Only initialized slots reach a PTE.
#[cfg(target_arch = "loongarch64")]
pub(crate) type ElfPages = Arc<Mutex<BTreeMap<usize, ElfBlock>>>;

#[cfg(target_arch = "loongarch64")]
pub(crate) struct ElfBlock {
    base: PhysAddr,
    // Absolute file offset of slot zero, modulo u64 for a leading partial block.
    offset: u64,
    snapshots: [Option<u64>; 4],
}

#[cfg(target_arch = "loongarch64")]
impl Drop for ElfBlock {
    fn drop(&mut self) {
        for lane in 0..4 {
            release_frame(self.base + lane * 4096, PageSize::Size4K);
        }
    }
}

#[cfg(target_arch = "loongarch64")]
fn acquire_elf_page(
    pages: &mut BTreeMap<usize, ElfBlock>,
    va: VirtAddr,
    offset: u64,
    id: u64,
    bytes: &[u8],
) -> AxResult<PhysAddr> {
    use alloc::collections::btree_map::Entry;

    debug_assert_eq!(bytes.len(), 4096);
    let lane = (va.as_usize() >> 12) & 3;
    let start = offset.wrapping_sub((lane * 4096) as u64);
    let key = (start / 4096) as usize % ELF_PAGES_SLOTS;
    let new_block = || -> AxResult<ElfBlock> {
        Ok(ElfBlock {
            base: super::alloc_frame_block().ok_or(AxError::NoMemory)?,
            offset: start,
            snapshots: [None; 4],
        })
    };
    let block = match pages.entry(key) {
        Entry::Vacant(slot) => slot.insert(new_block()?),
        Entry::Occupied(slot) => {
            let block = slot.into_mut();
            if block.offset != start || block.snapshots[lane].is_some_and(|old| old != id) {
                // Existing mappings keep their references to the previous generation.
                *block = new_block()?;
            }
            block
        }
    };
    let frame = block.base + lane * 4096;
    if block.snapshots[lane].is_none() {
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), phys_to_virt(frame).as_mut_ptr(), 4096);
        }
        block.snapshots[lane] = Some(id);
    }
    share_frame(frame)?;
    Ok(frame)
}

const SHARED_RO_FILE_LIMIT: usize = 16;
const RO_PREFAULT_PAGES: usize = 16;
const ELF_PAGES_SLOTS: usize = 256;

static RO_FILE_PAGES: Mutex<BTreeMap<u64, ElfPages>> = Mutex::new(BTreeMap::new());

pub(crate) fn shared_ro_file_pages(inode: u64) -> ElfPages {
    let mut table = RO_FILE_PAGES.lock();
    if let Some(pages) = table.get(&inode) {
        return pages.clone();
    }
    if table.len() >= SHARED_RO_FILE_LIMIT {
        table.clear();
    }
    let pages = Arc::new(Mutex::new(BTreeMap::new()));
    table.insert(inode, pages.clone());
    pages
}

struct CowFile {
    elf_pages: Option<ElfPages>,
    file: FileBackend,
    file_start: u64,
    file_end: Option<u64>,
}

/// Copy-on-write mapping backend.
///
/// This corresponds to the `MAP_PRIVATE` flag.
#[derive(Clone)]
pub struct CowBackend {
    start: VirtAddr,
    size: PageSize,
    file: Option<Arc<CowFile>>,
}

impl CowBackend {
    pub fn is_anonymous(&self) -> bool {
        self.file.is_none()
    }

    pub(crate) fn populate_anon_batch(
        &self,
        vaddr: VirtAddr,
        max_pages: usize,
        flags: MappingFlags,
        access_flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult<usize> {
        debug_assert!(self.file.is_none());
        debug_assert_eq!(self.size, PageSize::Size4K);
        let shared_zero = access_flags.contains(MappingFlags::READ)
            && !access_flags.contains(MappingFlags::WRITE);
        let pte_flags = if shared_zero { flags - MappingFlags::WRITE } else { flags };
        #[cfg(target_arch = "loongarch64")]
        let mut run = super::FrameRun::default();
        #[cfg(target_arch = "loongarch64")]
        let mut index = 0;
        match pt.map_4k_run(vaddr, max_pages, pte_flags, || {
            if shared_zero {
                acquire_zero_frame().ok()
            } else {
                #[cfg(target_arch = "loongarch64")]
                {
                    let next = run.take(vaddr + index * 4096, max_pages - index);
                    index += 1;
                    if let Some(frame) = next {
                        unsafe { super::zero_page_4k(phys_to_virt(frame).as_mut_ptr()) };
                        return Some(frame);
                    }
                }
                alloc_frame(true, PageSize::Size4K).ok()
            }
        }) {
            Ok(mapped) => {
                for _ in 0..mapped {
                    crate::profile::inc_pf_anon();
                }
                Ok(mapped)
            }
            Err(PagingError::AlreadyMapped) => {
                let (paddr, page_flags, page_size) = pt.query(vaddr)?;
                assert_eq!(self.size, page_size);
                if access_flags.contains(MappingFlags::WRITE)
                    && !page_flags.contains(MappingFlags::WRITE)
                {
                    self.handle_cow_fault(vaddr, paddr, flags, pt)?;
                    crate::profile::inc_pf_cow();
                    Ok(1)
                } else if page_flags.contains(access_flags) {
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            Err(PagingError::NoMemory) => Err(AxError::NoMemory),
            Err(_) => Err(AxError::BadAddress),
        }
    }

    fn visit_allocated(
        &self,
        range: VirtAddrRange,
        pt: &mut PageTableCursor,
        mut visit: impl FnMut(VirtAddr, &mut PageTableCursor) -> AxResult,
    ) -> AxResult {
        // Demand-paged regions can cover far more space than their resident pages.
        let mut next = range.start;
        let _ = pages_in(range, self.size)?;
        while let Some((first, end)) = pt.next_occupied_run(next, range.end) {
            for addr in pages_in(VirtAddrRange::new(first, end), self.size)? {
                visit(addr, pt)?;
            }
            next = end;
        }
        Ok(())
    }

    fn alloc_new_at(
        &self,
        vaddr: VirtAddr,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult {
        if !flags.contains(MappingFlags::WRITE)
            && let Some(backing) = &self.file
            && let Some(pages) = &backing.elf_pages
            && let FileBackend::Cached(cache) = &backing.file
            && vaddr >= self.start
            && let Some(offset) = backing.file_start.checked_add((vaddr - self.start) as u64)
            && backing.file_end.is_none_or(|end| end.saturating_sub(offset) >= 4096)
        {
            #[cfg(target_arch = "loongarch64")]
            let mapped = {
                let acquire = || {
                    let mut frame = None;
                    cache.with_resident_snapshot(offset, 4096, |id, bytes| {
                        frame = Some(acquire_elf_page(&mut pages.lock(), vaddr, offset, id, bytes));
                    });
                    frame
                };
                // A cold single-page fault can precede a fault on a full block.
                // Give it the same slot as grouped read-ahead.
                let frame = acquire().or_else(|| {
                    if cache.read_at(&mut [0u8; 1][..], offset) == Ok(1) { acquire() } else { None }
                });
                if let Some(Ok(frame)) = frame {
                    if let Err(err) = pt.map(vaddr, frame, PageSize::Size4K, flags) {
                        release_frame(frame, PageSize::Size4K);
                        return Err(err.into());
                    }
                    true
                } else {
                    false
                }
            };
            #[cfg(not(target_arch = "loongarch64"))]
            let mapped = {
                let mut mapped = false;
                cache.with_resident_snapshot(offset, 4096, |id, bytes| {
                    let mut pages = pages.lock();
                    let slot = pages.entry((offset as usize / 4096) % ELF_PAGES_SLOTS).or_default();
                    mapped = ElfEntryPage::install(slot, (id, offset), bytes, 0, vaddr, flags, pt).is_ok();
                });
                mapped
            };
            if mapped {
                crate::profile::inc_pf_file();
                return Ok(());
            }
        }
        let frame = alloc_frame(self.file.is_none(), self.size)?;

        if let Some(backing) = &self.file {
            let buf = unsafe {
                slice::from_raw_parts_mut(phys_to_virt(frame).as_mut_ptr(), self.size as _)
            };
            // vaddr can be smaller than self.start (at most 1 page) due to
            // non-aligned mappings, we need to keep the gap clean.
            let start = self.start.as_usize().saturating_sub(vaddr.as_usize());
            assert!(start < self.size as _);
            if start > 0 {
                buf[..start].fill(0);
            }

            let file_start = backing.file_start
                + vaddr.as_usize().saturating_sub(self.start.as_usize()) as u64;
            let max_read = backing
                .file_end
                .map_or(u64::MAX, |end| end.saturating_sub(file_start))
                .min((buf.len() - start) as u64) as usize;

            let read = if max_read > 0 {
                match backing
                    .file
                    .read_at(&mut &mut buf[start..start + max_read], file_start)
                {
                    Ok(n) => n,
                    Err(err) => {
                        dealloc_frame(frame, self.size);
                        return Err(err);
                    }
                }
            } else {
                0
            };
            if start + read < buf.len() {
                buf[start + read..].fill(0);
            }
        }
        if let Err(err) = pt.map(vaddr, frame, self.size, flags) {
            dealloc_frame(frame, self.size);
            return Err(err.into());
        }
        if self.file.is_some() {
            crate::profile::inc_pf_file();
        } else {
            crate::profile::inc_pf_anon();
        }
        Ok(())
    }

    #[cfg(target_arch = "loongarch64")]
    pub(crate) fn prefault_elf_block(&self, base: VirtAddr, flags: MappingFlags, pt: &mut PageTableCursor) -> bool {
        let Some(backing) = &self.file else { return false; };
        if backing.elf_pages.is_none() || base < self.start { return false; }
        let Some(offset) = backing.file_start.checked_add((base - self.start) as u64) else { return false; };
        if backing.file_end.is_some_and(|end| end.saturating_sub(offset) < 16384) {
            return false;
        }
        let FileBackend::Cached(cache) = &backing.file else { return false; };
        // A preceding read-ahead or a split VMA may have installed part of this
        // block. Preserve those PTEs (including any private contents) and fill
        // only missing spans from the same snapshot cache as single-page faults.
        let mut missing = [false; 4];
        for (i, slot) in missing.iter_mut().enumerate() {
            match pt.query(base + i * 4096) {
                Err(PagingError::NotMapped) => *slot = true,
                Ok((_, perm, PageSize::Size4K)) if perm.contains(flags) => (),
                _ => return false,
            }
        }
        let mut i = 0;
        while i < 4 {
            if !missing[i] {
                i += 1;
                continue;
            }
            let first = i;
            while i < 4 && missing[i] { i += 1; }
            let count = i - first;
            let off = offset + first as u64 * 4096;
            // Installing the resident prefix also tells us where the
            // first miss is. Hot blocks need just one cache traversal.
            let resident = self.map_ro_file_followers::<1>(base + first * 4096, count, flags, pt);
            if resident == count {
                continue;
            }
            for j in resident..count {
                if cache.read_at(&mut [0u8; 1][..], off + j as u64 * 4096) != Ok(1) {
                    return false;
                }
            }
            let left = count - resident;
            let next = base + (first + resident) * 4096;
            if self.map_ro_file_followers::<1>(next, left, flags, pt) != left {
                return false;
            }
        }
        true
    }

    pub(crate) fn map_ro_file_followers<const GROUP_PAGES: usize>(
        &self,
        first: VirtAddr,
        max_pages: usize,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> usize {
        if max_pages == 0
            || self.size != PageSize::Size4K
            || flags.contains(MappingFlags::WRITE)
        {
            return 0;
        }
        let Some(backing) = &self.file else {
            return 0;
        };
        let FileBackend::Cached(cache) = &backing.file else {
            return 0;
        };
        if first < self.start {
            return 0;
        }
        let Some(start) = backing.file_start.checked_add((first - self.start) as u64) else {
            return 0;
        };
        let end = backing.file_end.unwrap_or(u64::MAX);
        let count = max_pages.min(RO_PREFAULT_PAGES).min((end.saturating_sub(start) / 4096) as usize);
        let mut frames = [PhysAddr::from(0); RO_PREFAULT_PAGES];
        let mut len = 0;
        #[cfg(target_arch = "loongarch64")]
        let mut run = super::FrameRun::default();
        // Acquire the snapshot map once, inside the file-cache lock.
        // Release it before the page-table walk, including on short reads.
        let mut snapshots = None;
        cache.visit_resident_snapshots(start, count, |id, bytes| {
            let index = len;
            let offset = start + index as u64 * 4096;
            let allocate = || {
                #[cfg(target_arch = "loongarch64")]
                if let Some(frame) = run.take(first + index * 4096, count - index) {
                    return Ok(frame);
                }
                alloc_frame(false, PageSize::Size4K)
            };
            let result = if let Some(pages) = &backing.elf_pages {
                let pages = snapshots.get_or_insert_with(|| pages.lock());
                #[cfg(target_arch = "loongarch64")]
                { acquire_elf_page(pages, first + index * 4096, offset, id, bytes) }
                #[cfg(not(target_arch = "loongarch64"))]
                {
                    let slot = pages.entry((offset as usize / 4096) % ELF_PAGES_SLOTS).or_default();
                    ElfEntryPage::acquire(slot, (id, offset), bytes, 0, allocate)
                }
            } else {
                let mut allocate = allocate;
                allocate().inspect(|&frame| {
                    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), phys_to_virt(frame).as_mut_ptr(), 4096) };
                })
            };
            let Ok(frame) = result else { return false; };
            frames[len] = frame;
            len += 1;
            true
        });
        drop(snapshots);
        // A cache miss may truncate an eager window mid-group. Leave its
        // tail for demand faults and release the unused snapshot references.
        let ready = len / GROUP_PAGES * GROUP_PAGES;
        let mut mapped = 0;
        while mapped < ready {
            let mut frames = frames[mapped..ready].iter().copied();
            match pt.map_4k_run(first + mapped * 4096, ready - mapped, flags, || frames.next()) {
                Ok(n) if n > 0 => mapped += n,
                _ => break,
            }
        }
        for &frame in &frames[mapped..len] {
            release_frame(frame, PageSize::Size4K);
        }
        for _ in 0..mapped { crate::profile::inc_pf_file(); }
        mapped
    }

    fn share_page(
        &self,
        addr: VirtAddr,
        child_flags: MappingFlags,
        parent: &mut PageTableCursor,
        child: &mut PageTableCursor,
    ) -> AxResult {
        let (frame, old_flags, size) = match parent.query(addr) {
            Ok(entry) => entry,
            Err(PagingError::NotMapped) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        assert_eq!(size, self.size);
        if old_flags.contains(MappingFlags::WRITE) {
            parent.protect(addr, child_flags)?;
        }
        share_frame(frame)?;
        if let Err(e) = child.map(addr, frame, size, child_flags) {
            release_frame(frame, size);
            return Err(e.into());
        }
        Ok(())
    }

    /// The whole aligned block belongs to one writable anonymous VMA.
    #[cfg(target_arch = "loongarch64")]
    pub(crate) fn populate_private_block(
        &self,
        base: VirtAddr,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> bool {
        let mut old = [None; 4];
        for (i, slot) in old.iter_mut().enumerate() {
            match pt.query(base + i * 4096) {
                Ok((pa, perm, PageSize::Size4K)) if !perm.contains(MappingFlags::WRITE) => *slot = Some(pa),
                Err(PagingError::NotMapped) => (),
                _ => return false,
            }
        }
        if let Some(first) = old[0]
            && first.as_usize() % 16384 == 0
            && old.iter().enumerate().all(|(i, &pa)| {
                pa == Some(first + i * 4096)
                    && frame_counter(first + i * 4096).load(Ordering::Acquire) == 0
            })
        {
            // The sibling may already have exec'd or exited. Reuse the
            // private, contiguous run instead of copying four pages again.
            return (0usize..4).all(|i| pt.protect(base + i * 4096usize, flags).is_ok());
        }
        let mut run = super::FrameRun::default();
        for (i, old) in old.into_iter().enumerate() {
            let va = base + i * 4096;
            let Some(frame) = run.take(va, 4 - i) else { return false; };
            let dst = phys_to_virt(frame).as_mut_ptr();
            let result = if let Some(pa) = old {
                if ZERO_FRAME.get() == Some(&pa) {
                    unsafe { super::zero_page_4k(dst) };
                } else {
                    unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(pa).as_ptr(), dst, 4096) };
                }
                pt.remap(va, frame, flags).map(|_| ())
            } else {
                unsafe { super::zero_page_4k(dst) };
                pt.map(va, frame, PageSize::Size4K, flags)
            };
            if result.is_err() {
                dealloc_frame(frame, PageSize::Size4K);
                return false;
            }
            if let Some(pa) = old {
                release_frame(pa, PageSize::Size4K);
                crate::profile::inc_pf_cow();
            } else {
                crate::profile::inc_pf_anon();
            }
        }
        true
    }

    fn handle_cow_fault(
        &self,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult {
        if frame_counter(paddr).load(Ordering::Acquire) == 0 {
            pt.protect(vaddr, flags)?;
            return Ok(());
        }

        let from_zero = ZERO_FRAME.get() == Some(&paddr);
        let new_frame = alloc_frame(from_zero, self.size)?;
        if !from_zero {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(paddr).as_ptr(),
                    phys_to_virt(new_frame).as_mut_ptr(),
                    self.size as usize,
                );
            }
        }
        if let Err(err) = pt.remap(vaddr, new_frame, flags) {
            dealloc_frame(new_frame, self.size);
            return Err(err.into());
        }
        release_frame(paddr, self.size);
        Ok(())
    }
}

impl BackendOps for CowBackend {
    fn page_size(&self) -> PageSize {
        self.size
    }

    fn map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult {
        debug!("Cow::map: {range:?} {flags:?}",);
        // Use the demand-fault lock order: file cache before the ELF snapshot table.
        if flags.intersects(MappingFlags::READ | MappingFlags::EXECUTE)
            && !flags.contains(MappingFlags::WRITE)
            && self.file.as_ref().is_some_and(|file| file.elf_pages.is_some())
        {
            // Leave ragged edges to demand faults. Only prefault complete
            // 16 KiB groups inside both the VMA and the initialized segment.
            let first = range.start.max(self.start).align_up(16 * 1024usize);
            if first < range.end {
                let backing = self.file.as_ref().unwrap();
                let file_bytes = backing.file_end.unwrap_or(u64::MAX)
                    .saturating_sub(backing.file_start)
                    .saturating_sub((first - self.start) as u64);
                let available = (range.end - first).min(file_bytes as usize);
                let pages = (available / 16384 * 4).min(RO_PREFAULT_PAGES);
                #[cfg(target_arch = "loongarch64")]
                let pages = if backing.file_end.is_some() { pages.min(4) } else { pages };
                self.map_ro_file_followers::<4>(first, pages, flags, pt);
            }
        }
        Ok(())
    }

    fn unmap(&self, range: VirtAddrRange, pt: &mut PageTableCursor) -> AxResult {
        debug!("Cow::unmap: {range:?}");
        if self.size == PageSize::Size4K {
            // Collect only frames whose last reference disappeared. Keep
            // one inline buffer of allocator addresses, with no zero-filled
            // scratch arrays for sparse runs or fully shared fork mappings.
            let mut free = SmallVec::<[usize; 64]>::new();
            let result = pt.unmap_4k_range(range.start, range.end, |frame| {
                if release_last_owner(frame) {
                    free.push(phys_to_virt(frame).as_usize());
                    if free.len() == 64 {
                        global_allocator().dealloc_pages_4k_batch(&free, UsageKind::VirtMem);
                        free.clear();
                    }
                }
            });
            if !free.is_empty() {
                global_allocator().dealloc_pages_4k_batch(&free, UsageKind::VirtMem);
            }
            result?;
            return Ok(());
        }
        self.visit_allocated(range, pt, |addr, pt| {
            if let Ok((frame, _flags, page_size)) = pt.unmap(addr) {
                assert_eq!(page_size, self.size);
                release_frame(frame, self.size);
            }
            Ok(())
        })
    }

    fn protect(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult {
        if !flags.contains(MappingFlags::WRITE) {
            return Ok(pt.protect_region(range.start, range.size(), flags)?);
        }
        self.visit_allocated(range, pt, |addr, pt| {
            let (frame, _, page_size) = pt.query(addr)?;
            assert_eq!(page_size, self.size);
            let writable = frame_counter(frame).load(Ordering::Acquire) == 0;
            let pte_flags = if writable {
                flags
            } else {
                flags - MappingFlags::WRITE
            };
            pt.protect(addr, pte_flags)?;
            Ok(())
        })
    }

    fn populate(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        access_flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult<(usize, Option<PopulateCallback>)> {
        let mut pages = 0;
        for addr in pages_in(range, self.size)? {
            match pt.query(addr) {
                Ok((paddr, page_flags, page_size)) => {
                    assert_eq!(self.size, page_size);
                    if access_flags.contains(MappingFlags::WRITE)
                        && !page_flags.contains(MappingFlags::WRITE)
                    {
                        self.handle_cow_fault(addr, paddr, flags, pt)?;
                        crate::profile::inc_pf_cow();
                        pages += 1;
                    } else if page_flags.contains(access_flags) {
                        pages += 1;
                    }
                }
                // If the page is not mapped, try map it.
                Err(PagingError::NotMapped) => {
                    let zero_backed = self.file.as_ref().is_none_or(|file| {
                        file.file_end.is_some_and(|end| {
                            addr >= self.start
                                && (addr - self.start) as u64 >= end.saturating_sub(file.file_start)
                        })
                    });
                    if self.size == PageSize::Size4K && zero_backed
                        && access_flags.contains(MappingFlags::READ)
                        && !access_flags.contains(MappingFlags::WRITE)
                    {
                        let frame = acquire_zero_frame()?;
                        if let Err(err) = pt.map(addr, frame, self.size, flags - MappingFlags::WRITE) {
                            release_frame(frame, self.size);
                            return Err(err.into());
                        }
                        crate::profile::inc_pf_anon();
                    } else {
                        self.alloc_new_at(addr, flags, pt)?;
                    }
                    pages += 1;
                }
                Err(_) => return Err(AxError::BadAddress),
            }
        }
        Ok((pages, None))
    }

    fn clone_map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        old_pt: &mut PageTableCursor,
        new_pt: &mut PageTableCursor,
        _new_aspace: &Arc<Mutex<AddrSpace>>,
    ) -> AxResult<Backend> {
        if self.size == PageSize::Size4K {
            if let Err((failed, err)) = old_pt.share_cow_4k_range(
                new_pt, range.start, range.end, flags,
                |frame| share_frame(frame).map_err(|_| PagingError::NoMemory),
            ) {
                if failed > range.start {
                    self.unmap(VirtAddrRange::new(range.start, failed), new_pt)?;
                }
                return Err(err.into());
            }
            return Ok(Backend::Cow(self.clone()));
        }

        let child_flags = flags - MappingFlags::WRITE;
        self.visit_allocated(range, old_pt, |addr, old_pt| {
            if let Err(e) = self.share_page(addr, child_flags, old_pt, new_pt) {
                // The child has not yet published this memory area. Undo
                // the pages installed so far before the fork is abandoned.
                self.unmap(VirtAddrRange::new(range.start, addr), new_pt)?;
                return Err(e);
            }
            Ok(())
        })?;

        Ok(Backend::Cow(self.clone()))
    }
}

impl Backend {
    pub fn new_cow(
        start: VirtAddr,
        size: PageSize,
        file: FileBackend,
        file_start: u64,
        file_end: Option<u64>,
    ) -> Self {
        Self::Cow(CowBackend {
            start,
            size,
            file: Some(Arc::new(CowFile {
                file,
                file_start,
                file_end,
                elf_pages: None,
            })),
        })
    }

    pub(crate) fn with_elf_pages(mut self, pages: ElfPages) -> Self {
        if let Self::Cow(cow) = &mut self
            && let Some(file) = cow.file.as_mut().and_then(Arc::get_mut)
        {
            file.elf_pages = Some(pages);
        }
        self
    }

    pub fn new_alloc(start: VirtAddr, size: PageSize) -> Self {
        Self::Cow(CowBackend {
            start,
            size,
            file: None,
        })
    }
}
