use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    slice,
    sync::atomic::{AtomicU32, Ordering},
};

use axerrno::{AxError, AxResult};
use axfs::FileBackend;
use axhal::{
    mem::phys_to_virt,
    paging::{MappingFlags, PageSize, PageTableCursor, PagingError},
};
use axsync::Mutex;
use spin::Once;
use memory_addr::{MemoryAddr, PhysAddr, VirtAddr, VirtAddrRange};

use super::{
    AddrSpace, Backend, BackendOps, PopulateCallback, alloc_frame, dealloc_frame,
    dealloc_frames_4k_batch, pages_in,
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

fn release_frames_4k(frames: &[PhysAddr]) {
    let mut to_free = [PhysAddr::from(0); 64];
    for chunk in frames.chunks(to_free.len()) {
        let mut len = 0;
        for &frame in chunk {
            if release_last_owner(frame) {
                to_free[len] = frame;
                len += 1;
            }
        }
        dealloc_frames_4k_batch(&to_free[..len]);
    }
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
        let snapshot = (source.0, source.1, within_page, bytes.len());
        if slot.as_ref().is_none_or(|old| old.snapshot != snapshot) {
            let frame = alloc_frame(true, PageSize::Size4K)?;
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
        if let Err(err) = pt.map(addr, frame, PageSize::Size4K, flags) {
            release_frame(frame, PageSize::Size4K);
            return Err(err.into());
        }
        Ok(())
    }
}

impl Drop for ElfEntryPage {
    fn drop(&mut self) {
        release_frame(self.frame, PageSize::Size4K);
    }
}

/// Keep a bounded set of immutable, refcounted copies of resident ELF pages.
pub(crate) type ElfPages = Arc<Mutex<BTreeMap<usize, Option<ElfEntryPage>>>>;

const SHARED_RO_FILE_LIMIT: usize = 16;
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
        match pt.map_4k_run(vaddr, max_pages, flags, || {
            alloc_frame(true, PageSize::Size4K).ok()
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
            && let Some(offset) = backing.file_start.checked_add((vaddr - self.start) as u64)
            && backing.file_end.is_none_or(|end| end.saturating_sub(offset) >= 4096)
        {
            let mut mapped = false;
            cache.with_resident_snapshot(offset, 4096, |id, bytes| {
                let mut pages = pages.lock();
                let slot = pages.entry((offset as usize / 4096) % ELF_PAGES_SLOTS).or_default();
                mapped = ElfEntryPage::install(slot, (id, offset), bytes, 0, vaddr, flags, pt).is_ok();
            });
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

    pub(crate) fn map_ro_file_followers(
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
        let mut mapped = 0;
        for i in 0..max_pages {
            let vaddr = first + i * (PageSize::Size4K as usize);
            if vaddr < self.start || pt.query(vaddr).is_ok() {
                break;
            }
            let Some(offset) = backing.file_start.checked_add((vaddr - self.start) as u64) else {
                break;
            };
            if backing
                .file_end
                .is_some_and(|end| end.saturating_sub(offset) < 4096)
            {
                break;
            }
            let mut ok = false;
            cache.with_resident_snapshot(offset, 4096, |id, bytes| {
                if let Some(pages) = &backing.elf_pages {
                    let mut pages = pages.lock();
                    let slot = pages.entry((offset as usize / 4096) % ELF_PAGES_SLOTS).or_default();
                    ok = ElfEntryPage::install(slot, (id, offset), bytes, 0, vaddr, flags, pt).is_ok();
                } else if let Ok(frame) = alloc_frame(false, PageSize::Size4K) {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            bytes.as_ptr(),
                            phys_to_virt(frame).as_mut_ptr(),
                            4096,
                        );
                    }
                    if pt.map(vaddr, frame, PageSize::Size4K, flags).is_ok() {
                        ok = true;
                    } else {
                        dealloc_frame(frame, PageSize::Size4K);
                    }
                }
            });
            if !ok {
                break;
            }
            crate::profile::inc_pf_file();
            mapped += 1;
        }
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

        let new_frame = alloc_frame(false, self.size)?;
        unsafe {
            core::ptr::copy_nonoverlapping(
                phys_to_virt(paddr).as_ptr(),
                phys_to_virt(new_frame).as_mut_ptr(),
                self.size as usize,
            );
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
        if !flags.contains(MappingFlags::WRITE)
            && self.size == PageSize::Size4K
            && let Some(backing) = &self.file
            && let Some(pages) = &backing.elf_pages
            && let FileBackend::Cached(cache) = &backing.file
        {
            let range_start = range.start.max(self.start);
            if range_start < range.end {
                let min_off = backing.file_start + (range_start - self.start) as u64;
                let max_off = backing.file_start + (range.end - self.start) as u64;
                let max_off = backing.file_end.map_or(max_off, |end| max_off.min(end));
                let guard = pages.lock();
                for entry in guard.values().flatten() {
                    let (id, off, within, len) = entry.snapshot;
                    if within != 0 || len != 4096 || off < min_off || off + 4096 > max_off {
                        continue;
                    }
                    let delta = (off - backing.file_start) as usize;
                    let vaddr = self.start + delta;
                    if vaddr < range.start || vaddr + 4096 > range.end || !vaddr.is_aligned_4k() {
                        continue;
                    }
                    let mut valid = false;
                    cache.with_resident_snapshot(off, 4096, |cur_id, _| {
                        valid = cur_id == id;
                    });
                    if valid
                        && share_frame(entry.frame).is_ok()
                        && pt.map(vaddr, entry.frame, PageSize::Size4K, flags).is_err()
                    {
                        release_frame(entry.frame, PageSize::Size4K);
                    }
                }
            }
        }
        Ok(())
    }

    fn unmap(&self, range: VirtAddrRange, pt: &mut PageTableCursor) -> AxResult {
        debug!("Cow::unmap: {range:?}");
        if self.size == PageSize::Size4K {
            let _ = pages_in(range, PageSize::Size4K)?;
            let mut next = range.start;
            let mut freed = [PhysAddr::from(0); 64];
            while let Some((first, end)) = pt.next_occupied_run(next, range.end) {
                let mut cur = first;
                while cur < end {
                    let remaining_pages = (end.as_usize() - cur.as_usize()) >> 12;
                    let batch = remaining_pages.min(freed.len());
                    let mut freed_len = 0;
                    let scanned = pt.unmap_4k_run(cur, batch, |paddr| {
                        freed[freed_len] = paddr;
                        freed_len += 1;
                    })?;
                    release_frames_4k(&freed[..freed_len]);
                    cur += scanned << 12;
                }
                next = end;
            }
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
                    self.alloc_new_at(addr, flags, pt)?;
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
