use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    slice,
    sync::atomic::{AtomicU32, Ordering},
};

use axalloc::{UsageKind, global_allocator};
use axerrno::{AxError, AxResult};
use axfs::FileBackend;
use axhal::{
    mem::{phys_to_virt, virt_to_phys},
    paging::{MappingFlags, PageSize, PageTable, PageTableCursor, PagingError},
};
use axsync::Mutex;
use smallvec::SmallVec;
use spin::Once;
use memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};

use super::{
    AddrSpace, Backend, BackendOps, PopulateCallback, alloc_frame, dealloc_frame,
    pages_in,
};

// Reference updates can race with preemption even on a single CPU when
// the last network pin is dropped outside the original address-space lock.
// A private frame starts with one owner. Each counter counts only the extra
// owners; the last release therefore sees zero. Explicit hugetlb uses its head PFN.
// THPs use one count per constituent frame so one sibling can split alone.
struct FrameCounters {
    first_pfn: usize,
    counts: Vec<AtomicU32>,
}

static FRAME_COUNTERS: Once<Vec<FrameCounters>> = Once::new();
static PRIMARY_BASE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static PRIMARY_LEN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static PRIMARY_PTR: core::sync::atomic::AtomicPtr<AtomicU32> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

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
        // Cache the largest bank for O(1), fence-free lookups (hits high RAM on LA64).
        if let Some(best) = banks.iter().max_by_key(|b| b.counts.len()) {
            PRIMARY_BASE.store(best.first_pfn, Ordering::Relaxed);
            PRIMARY_LEN.store(best.counts.len(), Ordering::Relaxed);
            PRIMARY_PTR.store(best.counts.as_ptr().cast_mut(), Ordering::Relaxed);
        }
        Ok(banks)
    })?;
    Ok(())
}

#[inline(always)]
fn primary_counter_bank() -> (usize, usize, *mut AtomicU32) {
    (
        PRIMARY_BASE.load(Ordering::Relaxed),
        PRIMARY_LEN.load(Ordering::Relaxed),
        PRIMARY_PTR.load(Ordering::Relaxed),
    )
}

#[inline(always)]
fn frame_counter_cached(
    frame: PhysAddr,
    base: usize,
    len: usize,
    ptr: *mut AtomicU32,
) -> &'static AtomicU32 {
    let pfn = frame.as_usize() >> 12;
    let idx = pfn.wrapping_sub(base);
    if idx < len {
        // SAFETY: `base`/`len`/`ptr` came from `primary_counter_bank()` pointing
        // into the leaked/static `FRAME_COUNTERS` Vec and `idx < len`.
        return unsafe { &*ptr.add(idx) };
    }
    FRAME_COUNTERS.get().unwrap().iter()
        .find_map(|bank| bank.counts.get(pfn.wrapping_sub(bank.first_pfn)))
        .expect("COW frame outside allocator RAM")
}

#[inline(always)]
fn frame_counter(frame: PhysAddr) -> &'static AtomicU32 {
    let (base, len, ptr) = primary_counter_bank();
    frame_counter_cached(frame, base, len, ptr)
}

#[inline(always)]
pub(in crate::mm::aspace) fn is_private_frame(frame: PhysAddr) -> bool {
    frame_counter(frame).load(Ordering::Acquire) == 0
}

#[inline(always)]
pub(in crate::mm::aspace) fn frame_counter_addr(frame: PhysAddr) -> usize {
    frame_counter(frame) as *const AtomicU32 as usize
}

/// Check a `'static` counter address previously returned by `frame_counter_addr`.
///
/// # Safety
/// `addr` must have been returned by `frame_counter_addr` during this boot.
#[inline(always)]
pub(in crate::mm::aspace) unsafe fn is_private_counter_addr(addr: usize) -> bool {
    unsafe { &*(addr as *const AtomicU32) }.load(Ordering::Relaxed) == 0
}

#[inline(always)]
fn retain_counter_local(counter: &AtomicU32) -> AxResult {
    let n = counter.load(Ordering::Relaxed);
    if n < i32::MAX as u32 {
        counter.store(n + 1, Ordering::Relaxed);
        return Ok(());
    }
    Err(AxError::NoMemory)
}

#[inline(always)]
fn release_last_owner_cached(frame: PhysAddr, base: usize, len: usize, ptr: *mut AtomicU32) -> bool {
    release_counter_local(frame_counter_cached(frame, base, len, ptr))
}

#[inline(always)]
fn release_last_owner_local(frame: PhysAddr) -> bool {
    release_counter_local(frame_counter(frame))
}

#[inline(always)]
fn release_counter_local(counter: &AtomicU32) -> bool {
    let n = counter.load(Ordering::Relaxed);
    if n != 0 {
        counter.store(n - 1, Ordering::Relaxed);
        return false;
    }
    true
}

#[inline(always)]
fn retain_leaf_cached(
    base: PhysAddr,
    size: PageSize,
    fc_base: usize,
    fc_len: usize,
    fc_ptr: *mut AtomicU32,
) -> Result<(), PagingError> {
    if size == PageSize::Size4K {
        return retain_counter_local(frame_counter_cached(base, fc_base, fc_len, fc_ptr))
            .map_err(|_| PagingError::NoMemory);
    }
    retain_leaf(base, size)
}

#[inline]
fn retain_leaf_local(base: PhysAddr, size: PageSize) -> Result<(), PagingError> {
    if size == PageSize::Size4K {
        return retain_counter_local(frame_counter(base)).map_err(|_| PagingError::NoMemory);
    }
    retain_leaf(base, size)
}

#[inline]
fn retain_counter(counter: &AtomicU32) -> AxResult {
    if axtask::SINGLE_CPU {
        // One AMO is preemption-safe. Reserve the upper half of the
        // counter for in-flight increments which have to roll back. A
        // suspended increment still holds a live reference. There are
        // far fewer tasks than 2^31, even with one pending per task.
        if counter.fetch_add(1, Ordering::Relaxed) < i32::MAX as u32 {
            return Ok(());
        }
        counter.fetch_sub(1, Ordering::Relaxed);
        return Err(AxError::NoMemory);
    }
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
        .map(|_| ())
        .map_err(|_| AxError::NoMemory)
}

#[inline]
pub(in crate::mm::aspace) fn share_frame(frame: PhysAddr) -> AxResult {
    retain_counter(frame_counter(frame))
}

#[inline]
fn release_last_owner(frame: PhysAddr) -> bool {
    let counter = frame_counter(frame);
    if axtask::SINGLE_CPU {
        if counter.fetch_sub(1, Ordering::Relaxed) != 0 {
            return false;
        }
        // With no extra owner the frame is exclusively ours, and no one
        // can acquire a pin until we return it to the allocator.
        counter.store(0, Ordering::Relaxed);
        return true;
    }
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
        .is_err()
}

pub(in crate::mm::aspace) fn release_frame(frame: PhysAddr, size: PageSize) {
    if release_last_owner(frame) {
        dealloc_frame(frame, size);
    }
}

const THP: usize = PageSize::Size2M as usize;
const THP_PAGES: usize = THP / 4096;

fn thp_counts(base: PhysAddr) -> &'static [AtomicU32] {
    debug_assert!(base.is_aligned(THP));
    let pfn = base.as_usize() >> 12;
    FRAME_COUNTERS.get().unwrap().iter().find_map(|bank| {
        let start = pfn.checked_sub(bank.first_pfn)?;
        bank.counts.get(start..start + THP_PAGES)
    }).expect("THP outside allocator RAM")
}

// Holding the VMA lock pins all frames. A count that reaches zero cannot
// acquire another owner until this mapping itself is forked again.
fn private_thp(base: PhysAddr) -> bool {
    thp_counts(base).iter().all(|c| c.load(Ordering::Acquire) == 0)
}

fn retain_leaf(base: PhysAddr, size: PageSize) -> Result<(), PagingError> {
    if size == PageSize::Size4K {
        return share_frame(base).map_err(|_| PagingError::NoMemory);
    }
    debug_assert_eq!(size, PageSize::Size2M);
    let counts = thp_counts(base);
    for (i, count) in counts.iter().enumerate() {
        if retain_counter(count).is_err() {
            for prev in &counts[..i] {
                prev.fetch_sub(1, Ordering::AcqRel);
            }
            return Err(PagingError::NoMemory);
        }
    }
    Ok(())
}

fn release_thp(base: PhysAddr) {
    if private_thp(base) {
        dealloc_frame(base, PageSize::Size2M);
    } else {
        // A sibling may already have COWed or unmapped individual pages.
        for i in 0..THP_PAGES {
            release_frame(base + i * 4096, PageSize::Size4K);
        }
    }
}

// Each batch is private until the map callback consumes it. Recycle the
// unpublished tail when an occupied slot or the end of a leaf stops the run.
#[derive(Default)]
struct AnonBatch {
    frames: [usize; 16],
    next: usize,
    end: usize,
    clean: usize,
}

impl AnonBatch {
    fn take(&mut self, remaining: usize) -> Option<PhysAddr> {
        if self.next == self.end {
            self.next = 0;
            let n = remaining.min(self.frames.len());
            (self.end, self.clean) = global_allocator().take_anon_pages(&mut self.frames[..n]);
            if self.end == 0 { return None; }
        }
        let va = VirtAddr::from(self.frames[self.next]);
        if self.next >= self.clean {
            unsafe { super::zero_page_4k(va.as_mut_ptr()) };
        }
        self.next += 1;
        Some(virt_to_phys(va))
    }
}

impl Drop for AnonBatch {
    fn drop(&mut self) {
        if self.next != self.end {
            global_allocator().dealloc_pages_4k_batch(&self.frames[self.next..self.end], UsageKind::VirtMem);
        }
    }
}

// A permanent owner keeps the frame immutable even with a single mapped PTE.
static ZERO_FRAME: Once<PhysAddr> = Once::new();

#[cfg(any(target_arch = "riscv64", all(target_arch = "loongarch64", not(feature = "profile"))))]
impl AddrSpace {
    /// Return the unchecked prefix before a suffix of immutable zero pages.
    /// The first page of a stack buffer often shares a writable call frame.
    /// Only skip bytes whose *current* user PTE maps the permanent zero frame.
    #[inline(never)]
    pub(in crate::mm) fn zero_scan_prefix(&self, start: usize, len: usize) -> usize {
        let Some(&zero) = ZERO_FRAME.get() else { return len };
        let mut tail = start + len;
        while tail > start {
            let page = VirtAddr::from(tail - 1).align_down_4k();
            let Ok((pa, flags, size)) = self.pt.query(page) else { break };
            if pa != zero || size != PageSize::Size4K
                || !flags.contains(MappingFlags::USER | MappingFlags::READ)
                || flags.contains(MappingFlags::WRITE)
            {
                break;
            }
            tail = page.as_usize();
        }
        tail.saturating_sub(start)
    }
}

fn acquire_zero_frame() -> AxResult<PhysAddr> {
    let frame = *ZERO_FRAME.try_call_once(|| alloc_frame(true, PageSize::Size4K))?;
    share_frame(frame)?;
    Ok(frame)
}

/// Copy resident kernel bytes into a newly allocated private frame.
///
/// # Safety
/// Both ranges must be resident, valid for the given length, and disjoint.
#[inline]
unsafe fn copy_private_bytes(src: *const u8, dst: *mut u8, len: usize) {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if (256..=PAGE_SIZE_4K).contains(&len) && (src.addr() | dst.addr()) & 7 == 0 {
        // The architecture memcpy accepts kernel addresses on both sides.
        // Only mask IRQs for one page while LoongArch borrows vector registers.
        #[cfg(target_arch = "loongarch64")]
        let _irq = kernel_guard::IrqSave::new();
        if unsafe { axhal::asm::user_copy(dst, src, len) } == 0 {
            return;
        }
    }
    // Also overwrite any partial result before the frame can be published.
    unsafe { core::ptr::copy_nonoverlapping(src, dst, len) };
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
        // A complete snapshot overwrites every byte before publication.
        // Partial snapshots still need both surrounding gaps initialized.
        let full = within_page == 0 && bytes.len() == PAGE_SIZE_4K;
        let frame = Self::acquire(slot, source, bytes, within_page, || {
            alloc_frame(!full, PageSize::Size4K)
        })?;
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
                copy_private_bytes(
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

// The file page index is already reduced modulo ELF_PAGES_SLOTS.
// Allocate small groups lazily and retain the same collision policy,
// including the full generation and offset check at each access.
#[cfg(not(target_arch = "loongarch64"))]
type ElfSlot = ElfEntryPage;
#[cfg(target_arch = "loongarch64")]
type ElfSlot = ElfBlock;

const ELF_GROUP: usize = 16;
type ElfGroup = alloc::boxed::Box<[Option<ElfSlot>; ELF_GROUP]>;

#[derive(Default)]
pub(crate) struct ElfSlots {
    groups: [Option<ElfGroup>; ELF_PAGES_SLOTS / ELF_GROUP],
}

impl ElfSlots {
    #[inline]
    fn get(&self, key: usize) -> Option<&ElfSlot> {
        self.groups[key / ELF_GROUP].as_ref()?[key % ELF_GROUP].as_ref()
    }

    #[inline]
    fn slot(&mut self, key: usize) -> &mut Option<ElfSlot> {
        let group = self.groups[key / ELF_GROUP]
            .get_or_insert_with(|| alloc::boxed::Box::new(core::array::from_fn(|_| None)));
        &mut group[key % ELF_GROUP]
    }
}

pub(crate) type ElfPages = Arc<Mutex<ElfSlots>>;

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
    pages: &mut ElfSlots,
    va: VirtAddr,
    offset: u64,
    id: u64,
    bytes: &[u8],
) -> AxResult<PhysAddr> {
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
    let slot = pages.slot(key);
    if slot.as_ref().is_none_or(|block| {
        block.offset != start || block.snapshots[lane].is_some_and(|old| old != id)
    }) {
        // Existing mappings keep their references to the previous generation.
        *slot = Some(new_block()?);
    }
    let block = slot.as_mut().unwrap();
    let frame = block.base + lane * 4096;
    if block.snapshots[lane].is_none() {
        unsafe {
            copy_private_bytes(bytes.as_ptr(), phys_to_virt(frame).as_mut_ptr(), 4096);
        }
        block.snapshots[lane] = Some(id);
    }
    share_frame(frame)?;
    Ok(frame)
}

const SHARED_RO_FILE_LIMIT: usize = 16;
const RO_PREFAULT_PAGES: usize = 64;
const ELF_PAGES_SLOTS: usize = 256;

// The resident-snapshot walk may stop on any page, including the first.
// Initialize only the frame addresses successfully acquired by this walk.
struct CollectedFrames<const N: usize> {
    slots: [core::mem::MaybeUninit<PhysAddr>; N],
    len: usize,
}

impl<const N: usize> CollectedFrames<N> {
    #[inline]
    fn new() -> Self {
        Self { slots: [core::mem::MaybeUninit::uninit(); N], len: 0 }
    }

    #[inline]
    fn push(&mut self, frame: PhysAddr) {
        self.slots[self.len].write(frame);
        self.len += 1;
    }

    #[inline]
    fn initialized(&self) -> &[PhysAddr] {
        let prefix = &self.slots[..self.len];
        // SAFETY: push advances len only after initializing the next slot.
        // MaybeUninit<PhysAddr> has the size and alignment of PhysAddr.
        unsafe { slice::from_raw_parts(prefix.as_ptr().cast::<PhysAddr>(), prefix.len()) }
    }
}

static RO_FILE_PAGES: Mutex<BTreeMap<u64, ElfPages>> = Mutex::new(BTreeMap::new());

pub(crate) fn shared_ro_file_pages(inode: u64) -> ElfPages {
    let mut table = RO_FILE_PAGES.lock();
    if let Some(pages) = table.get(&inode) {
        return pages.clone();
    }
    if table.len() >= SHARED_RO_FILE_LIMIT {
        table.clear();
    }
    let pages = Arc::new(Mutex::new(ElfSlots::default()));
    table.insert(inode, pages.clone());
    pages
}

pub(crate) const ELF_WS_RO_CAP: usize = 64;
pub(crate) const ELF_WS_RW_CAP: usize = 32;

#[derive(Clone, Copy)]
pub(crate) struct ElfWsPage {
    pub(crate) vaddr: usize,
}

#[derive(Default)]
pub(crate) struct ElfWorkingSet {
    pub(crate) exec_count: u32,
    pub(crate) ro_overflow: core::sync::atomic::AtomicBool,
    pub(crate) rw_overflow: bool,
    pub(crate) ro_pages: Arc<Vec<ElfWsPage>>,
    pub(crate) rw_pages: Arc<Vec<ElfWsPage>>,
}

impl ElfWorkingSet {
    pub(crate) fn record_ro(&mut self, vaddr: usize) {
        if self.ro_overflow.load(Ordering::Relaxed) {
            return;
        }
        let Err(idx) = self.ro_pages.binary_search_by_key(&vaddr, |p| p.vaddr) else {
            return;
        };
        if self.ro_pages.len() >= ELF_WS_RO_CAP {
            self.ro_overflow.store(true, Ordering::Relaxed);
            return;
        }
        Arc::make_mut(&mut self.ro_pages).insert(idx, ElfWsPage { vaddr });
    }

    pub(crate) fn record_rw(&mut self, vaddr: usize) {
        if self.rw_overflow {
            return;
        }
        let Err(idx) = self.rw_pages.binary_search_by_key(&vaddr, |p| p.vaddr) else {
            return;
        };
        if self.rw_pages.len() >= ELF_WS_RW_CAP {
            self.rw_overflow = true;
            return;
        }
        Arc::make_mut(&mut self.rw_pages).insert(idx, ElfWsPage { vaddr });
    }
}

pub(crate) type SharedElfWorkingSet = Arc<Mutex<ElfWorkingSet>>;

/// Batch-install a contiguous run of learned read-only ELF pages.
/// Acquires the file cache lock once and the `ElfPages` snapshot lock once per run,
/// preserving the global lock order (file cache before `ElfPages`).
pub(crate) fn install_elf_ro_ws(
    pages: &ElfPages,
    cache: &axfs::CachedFile,
    seg: (usize, u64, u64),
    first: VirtAddr,
    count: usize,
    flags: MappingFlags,
    pt: &mut PageTableCursor,
) -> usize {
    if count == 0 {
        return 0;
    }
    let (seg_start, seg_file_offset, seg_file_end) = seg;
    debug_assert!(!flags.contains(MappingFlags::WRITE));
    let mut mapped_total = 0usize;
    let mut cur = first;
    let mut left = count;

    // Handle a partial leading page (if segment start is not 4K-aligned).
    if cur.as_usize() < seg_start {
        if install_elf_ro_page(pages, cache, seg, cur, flags, pt) {
            mapped_total += 1;
        }
        cur += PAGE_SIZE_4K;
        left -= 1;
        if left == 0 {
            return mapped_total;
        }
    }

    let file_start = seg_file_offset + cur.as_usize().saturating_sub(seg_start) as u64;
    let avail_full = (seg_file_end.saturating_sub(file_start) / PAGE_SIZE_4K as u64) as usize;
    let full_count = left.min(avail_full).min(ELF_WS_RO_CAP);

    if full_count > 0 {
        let mut frames = CollectedFrames::<ELF_WS_RO_CAP>::new();
        #[cfg(target_arch = "loongarch64")]
        let mut run = super::FrameRun::default();
        let mut snapshots = None;
        cache.visit_resident_snapshots::<false>(file_start, full_count, |id, bytes| {
            let index = frames.len;
            let offset = file_start + index as u64 * PAGE_SIZE_4K as u64;
            if snapshots.is_none() {
                snapshots = Some(pages.lock());
            }
            let guard = snapshots.as_mut().unwrap();
            let result = {
                #[cfg(target_arch = "loongarch64")]
                {
                    let _ = &mut run;
                    acquire_elf_page(guard, cur + index * PAGE_SIZE_4K, offset, id, bytes)
                }
                #[cfg(not(target_arch = "loongarch64"))]
                {
                    let slot = guard.slot((offset as usize / PAGE_SIZE_4K) % ELF_PAGES_SLOTS);
                    ElfEntryPage::acquire(slot, (id, offset), bytes, 0, || {
                        alloc_frame(false, PageSize::Size4K)
                    })
                }
            };
            let Ok(frame) = result else { return false };
            frames.push(frame);
            true
        });
        drop(snapshots);
        let frames = frames.initialized();
        let ready = frames.len();
        let mut mapped = 0usize;
        while mapped < ready {
            let mut iter = frames[mapped..ready].iter().copied();
            match pt.map_4k_run(cur + mapped * PAGE_SIZE_4K, ready - mapped, flags, || iter.next()) {
                Ok(n) if n > 0 => mapped += n,
                _ => break,
            }
        }
        for &frame in &frames[mapped..ready] {
            release_frame(frame, PageSize::Size4K);
        }
        for _ in 0..mapped {
            crate::profile::inc_pf_file();
        }
        mapped_total += mapped;
        cur += full_count * PAGE_SIZE_4K;
        left -= full_count;
    }

    // Handle any partial trailing page.
    while left > 0 {
        if install_elf_ro_page(pages, cache, seg, cur, flags, pt) {
            mapped_total += 1;
        }
        cur += PAGE_SIZE_4K;
        left -= 1;
    }
    mapped_total
}

/// Batch-install one learned read-only ELF page from the shared `ElfPages` snapshot cache.
pub(crate) fn install_elf_ro_page(
    pages: &ElfPages,
    cache: &axfs::CachedFile,
    seg: (usize, u64, u64),
    vaddr: VirtAddr,
    flags: MappingFlags,
    pt: &mut PageTableCursor,
) -> bool {
    let (seg_start, seg_file_offset, seg_file_end) = seg;
    debug_assert!(!flags.contains(MappingFlags::WRITE));
    if pt.query(vaddr).is_ok() {
        return false;
    }
    let page_start = vaddr.as_usize();
    let pad = seg_start.saturating_sub(page_start);
    if pad >= PAGE_SIZE_4K {
        return false;
    }
    let file_start = seg_file_offset + page_start.saturating_sub(seg_start) as u64;
    let max_read = seg_file_end
        .saturating_sub(file_start)
        .min((PAGE_SIZE_4K - pad) as u64) as usize;
    if max_read == 0 {
        return false;
    }
    #[cfg(target_arch = "loongarch64")]
    {
        if pad != 0 || max_read != PAGE_SIZE_4K {
            let Ok(frame) = alloc_frame(true, PageSize::Size4K) else {
                return false;
            };
            let mut copied = false;
            cache.with_resident_snapshot(file_start, max_read, |_id, bytes| {
                unsafe {
                    copy_private_bytes(
                        bytes.as_ptr(),
                        phys_to_virt(frame).as_mut_ptr().add(pad),
                        max_read,
                    );
                }
                copied = true;
            });
            if !copied {
                dealloc_frame(frame, PageSize::Size4K);
                return false;
            }
            if pt.map(vaddr, frame, PageSize::Size4K, flags).is_err() {
                dealloc_frame(frame, PageSize::Size4K);
                return false;
            }
            crate::profile::inc_pf_file();
            return true;
        }
        let mut frame = None;
        cache.with_resident_snapshot(file_start, PAGE_SIZE_4K, |id, bytes| {
            frame = Some(acquire_elf_page(&mut pages.lock(), vaddr, file_start, id, bytes));
        });
        if let Some(Ok(frame)) = frame {
            if pt.map(vaddr, frame, PageSize::Size4K, flags).is_err() {
                release_frame(frame, PageSize::Size4K);
                return false;
            }
            crate::profile::inc_pf_file();
            return true;
        }
        false
    }
    #[cfg(not(target_arch = "loongarch64"))]
    {
        let mut mapped = false;
        cache.with_resident_snapshot(file_start, max_read, |id, bytes| {
            let mut guard = pages.lock();
            let slot = guard.slot((file_start as usize / 4096) % ELF_PAGES_SLOTS);
            mapped = ElfEntryPage::install(slot, (id, file_start), bytes, pad, vaddr, flags, pt).is_ok();
        });
        if mapped {
            crate::profile::inc_pf_file();
        }
        mapped
    }
}

/// Prefault private ELF pages in one leaf walk per contiguous group. The
/// cursor checks vacancy before requesting a frame and publishes it only
/// after initialization. A failed prefault remains eligible for demand paging.
pub(crate) fn install_elf_rw_ws(
    cache: &axfs::CachedFile,
    seg: (usize, u64, u64),
    first: VirtAddr,
    count: usize,
    flags: MappingFlags,
    pt: &mut PageTableCursor,
) {
    debug_assert!(flags.contains(MappingFlags::WRITE));
    let mut index = 0;
    while index < count {
        let before = index;
        let start = first + index * PAGE_SIZE_4K;
        let _ = pt.map_4k_run(start, count - index, flags, || {
            let page = first + index * PAGE_SIZE_4K;
            index += 1;
            let frame = private_elf_frame(cache, seg, page)?;
            crate::profile::inc_pf_file();
            Some(frame)
        });
        // The cursor did not request any frame if the first slot was
        // occupied or no leaf could be allocated. Skip only that page.
        if index == before {
            index += 1;
        }
    }
}

/// Use the current file contents, never a previous process's writable frame.
fn private_elf_frame(
    cache: &axfs::CachedFile,
    (seg_start, seg_file_offset, seg_file_end): (usize, u64, u64),
    vaddr: VirtAddr,
) -> Option<PhysAddr> {
    let page_start = vaddr.as_usize();
    let pad = seg_start.saturating_sub(page_start);
    if pad >= PAGE_SIZE_4K {
        return None;
    }
    let file_start = seg_file_offset + page_start.saturating_sub(seg_start) as u64;
    let max_read = seg_file_end
        .saturating_sub(file_start)
        .min((PAGE_SIZE_4K - pad) as u64) as usize;
    // A large BSS tail is cheaper to clear with the architecture's page
    // zeroer. The copy below still covers only bytes inside the segment.
    let zeroed = PAGE_SIZE_4K - pad - max_read >= 512;
    let frame = alloc_frame(zeroed || max_read == 0, PageSize::Size4K).ok()?;
    if max_read > 0 {
        let buf = unsafe {
            slice::from_raw_parts_mut(phys_to_virt(frame).as_mut_ptr(), PAGE_SIZE_4K)
        };
        if pad > 0 && !zeroed {
            // SAFETY: the unpublished frame is private, aligned and 4 KiB.
            unsafe { super::zero_page_prefix(buf.as_mut_ptr(), pad) };
        }
        let mut copied = false;
        cache.with_resident_snapshot(file_start, max_read, |_id, bytes| {
            unsafe {
                copy_private_bytes(bytes.as_ptr(), buf.as_mut_ptr().add(pad), max_read);
            }
            copied = true;
        });
        let read = if copied {
            max_read
        } else {
            match cache.read_at(&mut buf[pad..pad + max_read], file_start) {
                Ok(n) => n,
                Err(_) => {
                    dealloc_frame(frame, PageSize::Size4K);
                    return None;
                }
            }
        };
        if (!zeroed || read < max_read) && pad + read < PAGE_SIZE_4K {
            buf[pad + read..].fill(0);
        }
    }
    Some(frame)
}

struct CowFile {
    elf_pages: Option<ElfPages>,
    elf_ws: Option<SharedElfWorkingSet>,
    file: FileBackend,
    file_start: u64,
    file_end: Option<u64>,
}

/// Immutable file bounds and shared ELF caches for one PT_LOAD header.
/// Only the loader, under its existing cache lock, initializes this slot.
#[derive(Default)]
pub(crate) struct ElfLoadSource(core::cell::OnceCell<Arc<CowFile>>);

/// Copy-on-write mapping backend.
///
/// This corresponds to the `MAP_PRIVATE` flag.
pub struct CowBackend {
    start: VirtAddr,
    size: PageSize,
    file: Option<Arc<CowFile>>,
    /// Non-zero when `[area.start(), guard_end)` is an untouched PROT_NONE
    /// guard prefix folded into this anonymous 4K VMA.
    guard_end: core::sync::atomic::AtomicUsize,
}

impl Clone for CowBackend {
    fn clone(&self) -> Self {
        Self {
            start: self.start,
            size: self.size,
            file: self.file.clone(),
            guard_end: core::sync::atomic::AtomicUsize::new(
                self.guard_end.load(Ordering::Relaxed),
            ),
        }
    }
}

impl CowBackend {
    pub fn is_anonymous(&self) -> bool {
        self.file.is_none()
    }

    #[inline(always)]
    pub(in crate::mm::aspace) fn guard_end(&self) -> usize {
        self.guard_end.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub(in crate::mm::aspace) fn set_guard_end(&self, end: usize) {
        self.guard_end.store(end, Ordering::Relaxed);
    }

    /// The caller has checked that this entire aligned extent lies in one
    /// anonymous VMA. Keep its logical granularity at 4 KiB for later splits.
    pub(crate) fn try_thp(
        &self,
        base: VirtAddr,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> bool {
        if self.size != PageSize::Size4K || self.file.is_some()
            || !flags.contains(MappingFlags::USER | MappingFlags::WRITE)
        {
            return false;
        }
        // A writable buffer can also reach this path via populate_area.
        // Removing an empty leaf shifts later TableFrame entries, invalidating
        // the fast fault slots' dirty pointers even if THP allocation fails.
        if axtask::SINGLE_CPU {
            super::super::anon_fault_disarm();
        }
        let mapped = pt.try_map_2m(base, flags, || {
            let alloc = global_allocator();
            // Optional speculation must leave at least 16 MiB for demand
            // faults, page tables and the rest of the kernel.
            let va = VirtAddr::from(alloc.try_anon_run(THP_PAGES, 4096)?);
            let pa = virt_to_phys(va);
            if !pa.is_aligned(THP) {
                dealloc_frame(pa, PageSize::Size2M);
                return None;
            }
            // SAFETY: a private contiguous run, not yet published in any PTE.
            for off in (0..THP).step_by(PAGE_SIZE_4K) {
                unsafe { super::zero_page_4k((va + off).as_mut_ptr()) };
            }
            Some(pa)
        }).is_ok();
        if mapped {
            crate::profile::inc_thp_map();
        }
        mapped
    }

    /// The caller must have verified a writable anonymous 4K VMA under
    /// the same address-space lock. No speculative neighbours or refill.
    #[inline(always)]
    pub(in crate::mm::aspace) fn try_single_write(
        page: VirtAddr, flags: MappingFlags, pt: &mut PageTable,
    ) -> bool {
        debug_assert!(flags.contains(MappingFlags::WRITE));
        // Sparse reservations need one lookup, no speculative neighbours
        // and no batch scratch space. Never refill under IRQ exclusion.
        pt.try_insert_4k(page, flags, || {
            let allow_dirty = axtask::SINGLE_CPU && !axtask::future::has_realtime_timer();
            let (addr, clean) = global_allocator().try_take_anon_page(allow_dirty)?;
            let va = VirtAddr::from(addr);
            if !clean {
                // SAFETY: the detached page has no other users and no
                // PTE can point to it until the callback returns.
                unsafe { super::zero_page_4k(va.as_mut_ptr()) };
            }
            Some(virt_to_phys(va))
        })
    }

    /// Only use existing leaves. A single write can also consume one detached
    /// frame on UP without an active realtime timer. Bulk faults still need
    /// pre-cleared frames. A miss consumes neither a frame nor a PTE.
    pub(crate) fn try_anon_irq_off(
        &self, page: VirtAddr, limit: usize, flags: MappingFlags, access: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> usize {
        debug_assert!(self.is_anonymous() && self.size == PageSize::Size4K);
        let count = limit.min(pt.vacant_leaf_capacity(page));
        if count == 0 { return 0; }
        if access.contains(MappingFlags::READ) && !access.contains(MappingFlags::WRITE) {
            let Some(&zero) = ZERO_FRAME.get() else { return 0 };
            return pt.map_4k_run(page, count, flags - MappingFlags::WRITE, || {
                share_frame(zero).ok().map(|()| zero)
            }).unwrap_or(0);
        }
        let mut batch = AnonBatch::default();
        let block = cfg!(target_arch = "loongarch64") && page.is_aligned(16384usize) && count >= 4;
        batch.end = global_allocator().take_clean_anon(&mut batch.frames[..count], block);
        if batch.end == 0 { return 0; }
        batch.clean = batch.end;
        let len = batch.end;
        pt.map_4k_run(page, len, flags, || batch.take(0)).unwrap_or(0)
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
        let mut index = 0;
        let mut batch = AnonBatch::default();
        match pt.map_4k_run(vaddr, max_pages, pte_flags, || {
            if shared_zero {
                acquire_zero_frame().ok()
            } else {
                let remaining = max_pages - index;
                index += 1;
                #[cfg(target_arch = "loongarch64")]
                {
                    let next = run.take(vaddr + (index - 1) * 4096, remaining);
                    if let Some((frame, clean)) = next {
                        if !clean {
                            unsafe { super::zero_page_4k(phys_to_virt(frame).as_mut_ptr()) };
                        }
                        return Some(frame);
                    }
                }
                batch.take(remaining)
            }
        }) {
            Ok(mapped) => {
                for _ in 0..mapped {
                    crate::profile::inc_pf_anon();
                }
                Ok(mapped)
            }
            Err(PagingError::AlreadyMapped | PagingError::MappedToHugePage) => {
                let (paddr, page_flags, page_size) = pt.query(vaddr)?;
                if access_flags.contains(MappingFlags::WRITE)
                    && !page_flags.contains(MappingFlags::WRITE)
                {
                    self.handle_cow_fault(vaddr, paddr, page_size, flags, pt)?;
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

    // Called only after the old translations have been invalidated. Keep
    // the preemption guard bounded by one leaf and outside allocator calls.
    fn release_batch(frames: &mut [usize]) -> usize {
        let mut free = 0;
        if axtask::SINGLE_CPU && frames.len() > 1 {
            let base = PRIMARY_BASE.load(Ordering::Relaxed);
            let len = PRIMARY_LEN.load(Ordering::Relaxed);
            let ptr = PRIMARY_PTR.load(Ordering::Relaxed);
            for first in (0..frames.len()).step_by(THP_PAGES) {
                let _guard = kernel_guard::NoPreempt::new();
                for i in first..(first + THP_PAGES).min(frames.len()) {
                    let frame = PhysAddr::from(frames[i]);
                    let idx = (frame.as_usize() >> 12).wrapping_sub(base);
                    let last = if idx < len {
                        // SAFETY: immutable bank storage as in frame_counter.
                        release_counter_local(unsafe { &*ptr.add(idx) })
                    } else {
                        release_last_owner_local(frame)
                    };
                    if last {
                        frames[free] = phys_to_virt(frame).as_usize();
                        free += 1;
                    }
                }
            }
        } else {
            for i in 0..frames.len() {
                let pa = PhysAddr::from(frames[i]);
                if release_last_owner(pa) {
                    frames[free] = phys_to_virt(pa).as_usize();
                    free += 1;
                }
            }
        }
        free
    }

    /// Discard a small (<= 64 page) 4K anonymous range without a `CowBackend`
    /// allocation, zero-initializing the batch buffer, or touching a `SmallVec`.
    pub(in crate::mm::aspace) fn discard_small_anon_range(
        range: VirtAddrRange,
        pt: &mut PageTableCursor,
    ) -> AxResult {
        const SMALL_PAGES: usize = 64;
        debug_assert!(range.size() <= SMALL_PAGES * 4096);
        use core::mem::MaybeUninit;
        let mut frames = [const { MaybeUninit::<usize>::uninit() }; SMALL_PAGES];
        let mut count = 0usize;
        let result = pt.unmap_mixed_range(
            range.start,
            range.end,
            |pa| {
                if count < SMALL_PAGES {
                    frames[count].write(pa.as_usize());
                    count += 1;
                }
            },
            None,
        );
        pt.flush();
        if count != 0 {
            // SAFETY: frames[..count] were initialized by the callback above.
            let slice = unsafe {
                core::slice::from_raw_parts_mut(frames.as_mut_ptr().cast::<usize>(), count)
            };
            let free = Self::release_batch(slice);
            global_allocator().dealloc_pages_4k_batch(&slice[..free], UsageKind::VirtMem);
        }
        result?;
        Ok(())
    }

    /// Gather frames for a live address space. Keep references until the
    /// cursor has invalidated every old translation, including partial errors.
    /// The teardown path has a separate outer no-preempt/root-flush guard.
    pub(in crate::mm::aspace) fn discard(&self, range: VirtAddrRange, pt: &mut PageTableCursor) -> AxResult {
        if self.size != PageSize::Size4K {
            return self.visit_allocated(range, pt, |addr, pt| {
                let (pa, _, size) = pt.unmap(addr)?;
                pt.flush();
                release_frame(pa, size);
                Ok(())
            });
        }
        // Fast path for small regions (e.g. thread stacks <= 256 KiB).
        if range.size() <= 64 * 4096 {
            return Self::discard_small_anon_range(range, pt);
        }
        // Bound metadata under pressure. One inline batch covers a whole
        // leaf table. Larger batches are optional and never split a THP.
        let mut frames = SmallVec::<[usize; THP_PAGES]>::new();
        let mut huge = SmallVec::<[PhysAddr; 8]>::new();
        if range.size() > THP {
            let _ = frames.try_reserve_exact((range.size() / 4096).min(8 * THP_PAGES));
        }
        let mut start = range.start;
        while start < range.end {
            let mut end = range.end;
            if end - start > frames.capacity() * 4096 {
                // Do not iterate one batch per hole in a sparse reservation.
                let Some((first, _)) = pt.next_occupied_run(start, end) else { break };
                start = first;
                if end - start > frames.capacity() * 4096 {
                    end = (start + frames.capacity() * 4096).align_down(THP);
                }
            }
            let cap = frames.capacity();
            let result = pt.unmap_mixed_range(start, end,
                |pa| {
                    if frames.len() < cap {
                        // SAFETY: len < cap was just checked, so push cannot reallocate.
                        unsafe {
                            let len = frames.len();
                            frames.as_mut_ptr().add(len).write(pa.as_usize());
                            frames.set_len(len + 1);
                        }
                    } else {
                        frames.push(pa.as_usize());
                    }
                },
                Some(&mut |pa| huge.push(pa)));
            // The cursor selects targeted fences for up to 32 translations
            // and a single address-space invalidation above that threshold.
            pt.flush();
            for pa in huge.drain(..) { release_thp(pa); }
            if !frames.is_empty() {
                let free = Self::release_batch(&mut frames);
                global_allocator().dealloc_pages_4k_batch(&frames[..free], UsageKind::VirtMem);
                frames.clear();
            }
            result?;
            start = end;
        }
        Ok(())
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
            let mut addr = first;
            while addr < end {
                let (_, _, size) = pt.query(addr)?;
                visit(addr, pt)?;
                addr += size as usize;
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
                #[cfg(target_arch = "riscv64")]
                cache.read_around_exec(offset);
                let mut mapped = false;
                cache.with_resident_snapshot(offset, 4096, |id, bytes| {
                    let mut pages = pages.lock();
                    let slot = pages.slot((offset as usize / 4096) % ELF_PAGES_SLOTS);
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
    pub(crate) fn prefault_elf_block(
        &self, base: VirtAddr, flags: MappingFlags, from_user: bool, pt: &mut PageTableCursor,
    ) -> bool {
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
            let resident = self.map_ro_file_followers::<false>(base + first * 4096, count, flags, pt);
            if resident == count {
                continue;
            }
            // The resident lookup has dropped its cache and snapshot locks.
            // Warm complete executable pages only on the sleepable user fault
            // path. Keep the original demand reads for misses and short files.
            if from_user && flags.contains(MappingFlags::EXECUTE)
                && axhal::asm::irqs_enabled() && !axtask::future::has_realtime_timer()
            {
                cache.read_around_exec(off + resident as u64 * 4096);
            }
            for j in resident..count {
                if cache.read_at(&mut [0u8; 1][..], off + j as u64 * 4096) != Ok(1) {
                    return false;
                }
            }
            let left = count - resident;
            let next = base + (first + resident) * 4096;
            if self.map_ro_file_followers::<false>(next, left, flags, pt) != left {
                return false;
            }
        }
        true
    }

    pub(crate) fn has_snapshots(&self) -> bool {
        self.file.as_ref().is_some_and(|f| f.elf_pages.is_some())
    }

    pub(crate) fn has_working_set(&self) -> bool {
        self.file.as_ref().is_some_and(|f| f.elf_ws.is_some())
    }

    pub(crate) fn has_compact_ws(&self) -> bool {
        self.file.as_ref().is_some_and(|f| {
            f.elf_ws.as_ref().is_some_and(|ws| {
                !ws.lock().ro_overflow.load(Ordering::Relaxed)
            })
        })
    }

    /// Non-blocking check for IRQ-off page-fault fast path.
    /// Returns `Some(true)` if compact WS active, `Some(false)` if no WS or overflowed,
    /// `None` if contended (caller should fall back to normal fault handling).
    pub(crate) fn try_has_compact_ws(&self) -> Option<bool> {
        let Some(ws) = self.file.as_ref().and_then(|f| f.elf_ws.as_ref()) else {
            return Some(false);
        };
        let guard = ws.try_lock()?;
        Some(!guard.ro_overflow.load(Ordering::Relaxed))
    }

    pub(crate) fn try_record_ws_ro(&self, vaddr: VirtAddr) {
        if let Some(ws) = self.file.as_ref().and_then(|f| f.elf_ws.as_ref())
            && let Some(mut guard) = ws.try_lock()
        {
            guard.record_ro(vaddr.align_down_4k().as_usize());
        }
    }

    pub(crate) fn record_ws_fault(&self, vaddr: VirtAddr, flags: MappingFlags) {
        if let Some(ws) = self.file.as_ref().and_then(|f| f.elf_ws.as_ref()) {
            let page = vaddr.align_down_4k().as_usize();
            if flags.contains(MappingFlags::WRITE) {
                ws.lock().record_rw(page);
            } else {
                ws.lock().record_ro(page);
            }
        }
    }

    /// Use only pinned immutable snapshots and existing page tables on the
    /// interrupt-disabled path. Always stop at a hole or a different generation.
    pub(crate) fn map_ro_file_followers<const NOWAIT: bool>(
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
        let count = if NOWAIT {
            if backing.elf_pages.is_none() { return 0; }
            count.min(pt.vacant_leaf_capacity(first))
        } else { count };
        if count == 0 { return 0; }
        let mut frames = CollectedFrames::<RO_PREFAULT_PAGES>::new();
        #[cfg(target_arch = "loongarch64")]
        let mut run = super::FrameRun::default();
        // Acquire the snapshot map once, inside the file-cache lock.
        // Release it before the page-table walk, including on short reads.
        let mut snapshots = None;
        cache.visit_resident_snapshots::<NOWAIT>(start, count, |id, bytes| {
            let index = frames.len;
            let offset = start + index as u64 * 4096;
            let allocate = || {
                #[cfg(target_arch = "loongarch64")]
                if let Some((frame, _)) = run.take(first + index * 4096, count - index) {
                    return Ok(frame);
                }
                alloc_frame(false, PageSize::Size4K)
            };
            let result = if let Some(pages) = &backing.elf_pages {
                if snapshots.is_none() {
                    snapshots = if NOWAIT { pages.try_lock() } else { Some(pages.lock()) };
                }
                let Some(pages) = snapshots.as_mut() else { return false };
                if NOWAIT {
                    #[cfg(target_arch = "loongarch64")]
                    let frame = {
                        let lane = ((first.as_usize() >> 12) + index) & 3;
                        let base = offset.wrapping_sub(lane as u64 * 4096);
                        let key = (base / 4096) as usize % ELF_PAGES_SLOTS;
                        let Some(block) = pages.get(key) else { return false };
                        if block.offset != base || block.snapshots[lane] != Some(id) {
                            return false;
                        }
                        block.base + lane * 4096
                    };
                    #[cfg(not(target_arch = "loongarch64"))]
                    let frame = {
                        let key = (offset as usize / 4096) % ELF_PAGES_SLOTS;
                        let Some(page) = pages.get(key) else { return false };
                        if page.snapshot != (id, offset, 0, 4096) { return false; }
                        page.frame
                    };
                    share_frame(frame).map(|()| frame)
                } else {
                    #[cfg(target_arch = "loongarch64")]
                    { acquire_elf_page(pages, first + index * 4096, offset, id, bytes) }
                    #[cfg(not(target_arch = "loongarch64"))]
                    {
                        let slot = pages.slot((offset as usize / 4096) % ELF_PAGES_SLOTS);
                        ElfEntryPage::acquire(slot, (id, offset), bytes, 0, allocate)
                    }
                }
            } else {
                let mut allocate = allocate;
                allocate().inspect(|&frame| {
                    unsafe { copy_private_bytes(bytes.as_ptr(), phys_to_virt(frame).as_mut_ptr(), 4096) };
                })
            };
            let Ok(frame) = result else { return false; };
            frames.push(frame);
            true
        });
        drop(snapshots);
        // Every collected frame covers a complete initialized file page.
        // A PTE collision can still shorten the installed prefix.
        let frames = frames.initialized();
        let ready = frames.len();
        let mut mapped = 0;
        while mapped < ready {
            let mut frames = frames[mapped..ready].iter().copied();
            match pt.map_4k_run(first + mapped * 4096, ready - mapped, flags, || frames.next()) {
                Ok(n) if n > 0 => mapped += n,
                _ => break,
            }
        }
        for &frame in &frames[mapped..ready] {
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
            let Some((frame, clean)) = run.take(va, 4 - i) else { return false; };
            let dst = phys_to_virt(frame).as_mut_ptr();
            let result = if let Some(pa) = old {
                if ZERO_FRAME.get() == Some(&pa) {
                    if !clean {
                        unsafe { super::zero_page_4k(dst) };
                    }
                } else {
                    unsafe { copy_private_bytes(phys_to_virt(pa).as_ptr(), dst, 4096) };
                }
                pt.remap(va, frame, flags).map(|_| ())
            } else {
                if !clean {
                    unsafe { super::zero_page_4k(dst) };
                }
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

    pub(in crate::mm::aspace) fn handle_cow_fault(
        &self,
        vaddr: VirtAddr,
        paddr: PhysAddr,
        page_size: PageSize,
        flags: MappingFlags,
        pt: &mut PageTableCursor,
    ) -> AxResult {
        if page_size != self.size {
            debug_assert_eq!(page_size, PageSize::Size2M);
            debug_assert!(self.is_anonymous() && self.size == PageSize::Size4K);
            if private_thp(paddr.align_down(THP)) {
                pt.protect(vaddr, flags)?;
                return Ok(());
            }
            // query() included the offset into the huge page. It is exactly
            // the 4 KiB source frame once the mapping is demoted.
            pt.split_2m(vaddr)?;
            crate::profile::inc_thp_split();
        }
        let single = axtask::SINGLE_CPU;
        let is_zero = if single {
            frame_counter(paddr).load(Ordering::Relaxed) == 0
        } else {
            frame_counter(paddr).load(Ordering::Acquire) == 0
        };
        if is_zero {
            pt.protect(vaddr, flags)?;
            return Ok(());
        }

        let from_zero = ZERO_FRAME.get() == Some(&paddr);
        let new_frame = alloc_frame(from_zero, self.size)?;
        if !from_zero {
            unsafe {
                copy_private_bytes(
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
            && !self.has_compact_ws()
        {
            // Include unaligned 16 KiB group edges, but never map a
            // partial ELF/file page, a hole or the next VMA.
            let first = range.start.max(self.start).align_up_4k();
            if first < range.end {
                let count = (range.end - first) / 4096;
                self.map_ro_file_followers::<false>(first, count, flags, pt);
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
            let (fc_base, fc_len, fc_ptr) = primary_counter_bank();
            let result = if axtask::SINGLE_CPU {
                let _guard = kernel_guard::NoPreempt::new();
                pt.unmap_mixed_range(range.start, range.end, |frame| {
                    if release_last_owner_cached(frame, fc_base, fc_len, fc_ptr) {
                        free.push(phys_to_virt(frame).as_usize());
                        if free.len() == 64 {
                            global_allocator().dealloc_pages_4k_batch(&free, UsageKind::VirtMem);
                            free.clear();
                        }
                    }
                }, Some(&mut release_thp))
            } else {
                pt.unmap_mixed_range(range.start, range.end, |frame| {
                    if release_last_owner(frame) {
                        free.push(phys_to_virt(frame).as_usize());
                        if free.len() == 64 {
                            global_allocator().dealloc_pages_4k_batch(&free, UsageKind::VirtMem);
                            free.clear();
                        }
                    }
                }, Some(&mut release_thp))
            };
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
        // Explicit huge mappings can include 1 GiB entries. Keep the
        // generic walker there; base-page VMAs can only contain 2 MiB THPs.
        if self.size != PageSize::Size4K {
            if !flags.contains(MappingFlags::WRITE) {
                return Ok(pt.protect_region(range.start, range.size(), flags)?);
            }
            return self.visit_allocated(range, pt, |addr, pt| {
                let (frame, _, _) = pt.query(addr)?;
                let shared = frame_counter(frame).load(Ordering::Acquire) != 0;
                pt.protect(addr, if shared { flags - MappingFlags::WRITE } else { flags })?;
                Ok(())
            });
        }
        pt.protect_mixed_range(range.start, range.end, |frame, size| {
            if !flags.contains(MappingFlags::WRITE) {
                return flags;
            }
            let writable = if size.is_huge() {
                private_thp(frame)
            } else {
                frame_counter(frame).load(Ordering::Acquire) == 0
            };
            if writable { flags } else { flags - MappingFlags::WRITE }
        })?;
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
        let _ = pages_in(range, self.size)?;
        let mut addr = range.start;
        while addr < range.end {
            let mut step = self.size as usize;
            match pt.query(addr) {
                Ok((paddr, page_flags, page_size)) => {
                    if access_flags.contains(MappingFlags::WRITE)
                        && !page_flags.contains(MappingFlags::WRITE)
                    {
                        self.handle_cow_fault(addr, paddr, page_size, flags, pt)?;
                        crate::profile::inc_pf_cow();
                        pages += 1;
                    } else if page_flags.contains(access_flags) {
                        step = (range.end - addr).min(page_size as usize - page_size.align_offset(addr.as_usize()));
                        pages += step / self.size as usize;
                    }
                }
                // If the page is not mapped, try map it.
                Err(PagingError::NotMapped) => {
                    if addr.is_aligned(THP) && range.end - addr >= THP
                        && access_flags.contains(MappingFlags::WRITE)
                        && self.try_thp(addr, flags, pt)
                    {
                        pages += THP_PAGES;
                        addr += THP;
                        continue;
                    }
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
            addr += step;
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
            let (fc_base, fc_len, fc_ptr) = primary_counter_bank();
            let mut start = range.start;
            while start < range.end {
                let end = super::super::edit_end(old_pt, start, range.end);
                let res = if axtask::SINGLE_CPU {
                    let _guard = kernel_guard::NoPreempt::new();
                    old_pt.share_cow_range(new_pt, start, end, flags, |frame, size| {
                        retain_leaf_cached(frame, size, fc_base, fc_len, fc_ptr)
                    })
                } else {
                    old_pt.share_cow_range(new_pt, start, end, flags, retain_leaf)
                };
                if let Err((failed, err)) = res {
                    if failed > range.start {
                        self.unmap(VirtAddrRange::new(range.start, failed), new_pt)?;
                    }
                    return Err(err.into());
                }
                if end < range.end && axtask::future::rt_timer_due() {
                    old_pt.flush();
                    axtask::future::poll_rt_preempt();
                }
                start = end;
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
                elf_ws: None,
            })),
            guard_end: core::sync::atomic::AtomicUsize::new(0),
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

    pub(crate) fn new_elf_cow(
        start: VirtAddr,
        slot: Option<&ElfLoadSource>,
        cache: &axfs::CachedFile,
        bounds: (u64, u64),
        ws: &SharedElfWorkingSet,
        pages: Option<&ElfPages>,
    ) -> Self {
        let source = || Arc::new(CowFile {
            file: FileBackend::Cached(cache.clone()),
            file_start: bounds.0,
            file_end: Some(bounds.1),
            elf_ws: Some(ws.clone()),
            elf_pages: pages.cloned(),
        });
        let file = match slot {
            Some(slot) => slot.0.get_or_init(source).clone(),
            None => source(),
        };
        // The same ELF can be loaded at another base. Its address and
        // mutable guard state belong to this particular mapping.
        Self::Cow(CowBackend {
            start,
            size: PageSize::Size4K,
            file: Some(file),
            guard_end: core::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub fn new_alloc(start: VirtAddr, size: PageSize) -> Self {
        Self::Cow(CowBackend {
            start,
            size,
            file: None,
            guard_end: core::sync::atomic::AtomicUsize::new(0),
        })
    }
}
