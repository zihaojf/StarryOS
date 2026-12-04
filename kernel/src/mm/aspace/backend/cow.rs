use alloc::{collections::BTreeMap, sync::Arc};
use core::slice;

use axerrno::{AxError, AxResult};
use axfs::FileBackend;
use axhal::{
    mem::phys_to_virt,
    paging::{MappingFlags, PageSize, PageTableCursor, PagingError},
};
use axsync::Mutex;
use kspin::SpinNoIrq;
use memory_addr::{PhysAddr, VirtAddr, VirtAddrRange};

use super::{
    AddrSpace, Backend, BackendOps, PopulateCallback, alloc_frame, dealloc_frame, pages_in,
};

/// A private mapping owns its frame outright until fork shares it. Only
/// additional mappings need an entry. The owning address-space lock pins
/// the caller's mapping throughout a fault, fork, or unmap.
static EXTRA_REFS: SpinNoIrq<BTreeMap<PhysAddr, u32>> = SpinNoIrq::new(BTreeMap::new());

fn share_frame(frame: PhysAddr) -> AxResult {
    let mut refs = EXTRA_REFS.lock();
    let extra = refs.entry(frame).or_insert(0);
    *extra = extra.checked_add(1).ok_or(AxError::NoMemory)?;
    Ok(())
}

fn release_frame(frame: PhysAddr, size: PageSize) {
    let mut refs = EXTRA_REFS.lock();
    if let Some(extra) = refs.get_mut(&frame) {
        *extra -= 1;
        if *extra == 0 {
            refs.remove(&frame);
        }
    } else {
        drop(refs);
        dealloc_frame(frame, size);
    }
}

/// One immutable entry-page image per hot static ELF. Its owner uses the
/// same frame reference accounting as fork and mprotect.
pub(crate) struct ElfEntryPage(PhysAddr);

impl ElfEntryPage {
    pub(crate) fn install(
        slot: &mut Option<Self>,
        bytes: &[u8],
        within_page: usize,
        addr: VirtAddr,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult {
        debug_assert!(!flags.contains(MappingFlags::WRITE));
        let matches = slot.as_ref().is_some_and(|old| {
            let data = unsafe {
                slice::from_raw_parts(phys_to_virt(old.0).as_ptr(), PageSize::Size4K as usize)
            };
            data[within_page..within_page + bytes.len()] == *bytes
        });
        if !matches {
            let frame = alloc_frame(true, PageSize::Size4K)?;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    phys_to_virt(frame).as_mut_ptr().add(within_page),
                    bytes.len(),
                );
            }
            *slot = Some(Self(frame));
        }
        let frame = slot.as_ref().unwrap().0;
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
        release_frame(self.0, PageSize::Size4K);
    }
}

/// Copy-on-write mapping backend.
///
/// This corresponds to the `MAP_PRIVATE` flag.
#[derive(Clone)]
pub struct CowBackend {
    start: VirtAddr,
    size: PageSize,
    file: Option<(FileBackend, u64, Option<u64>)>,
}

impl CowBackend {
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
        let frame = alloc_frame(true, self.size)?;

        if let Some((file, file_start, file_end)) = &self.file {
            let buf = unsafe {
                slice::from_raw_parts_mut(phys_to_virt(frame).as_mut_ptr(), self.size as _)
            };
            // vaddr can be smaller than self.start (at most 1 page) due to
            // non-aligned mappings, we need to keep the gap clean.
            let start = self.start.as_usize().saturating_sub(vaddr.as_usize());
            assert!(start < self.size as _);

            let file_start =
                *file_start + vaddr.as_usize().saturating_sub(self.start.as_usize()) as u64;
            let max_read = file_end
                .map_or(u64::MAX, |end| end.saturating_sub(file_start))
                .min((buf.len() - start) as u64) as usize;

            if let Err(err) = file.read_at(&mut &mut buf[start..start + max_read], file_start) {
                dealloc_frame(frame, self.size);
                return Err(err);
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
        if !EXTRA_REFS.lock().contains_key(&paddr) {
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
        _pt: &mut PageTableCursor,
    ) -> AxResult {
        debug!("Cow::map: {range:?} {flags:?}",);
        Ok(())
    }

    fn unmap(&self, range: VirtAddrRange, pt: &mut PageTableCursor) -> AxResult {
        debug!("Cow::unmap: {range:?}");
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
        for addr in pages_in(range, self.size)? {
            match pt.query(addr) {
                Ok((frame, _, _)) => {
                    let writable = !EXTRA_REFS.lock().contains_key(&frame);
                    let pte_flags = if writable {
                        flags
                    } else {
                        flags - MappingFlags::WRITE
                    };
                    pt.protect(addr, pte_flags)?;
                }
                Err(PagingError::NotMapped) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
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
            file: Some((file, file_start, file_end)),
        })
    }

    pub fn new_alloc(start: VirtAddr, size: PageSize) -> Self {
        Self::Cow(CowBackend {
            start,
            size,
            file: None,
        })
    }
}
