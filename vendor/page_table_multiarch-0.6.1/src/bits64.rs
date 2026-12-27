use core::{marker::PhantomData, ops::Deref};

use arrayvec::ArrayVec;
use memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr};

use crate::{
    GenericPTE, MappingFlags, PageSize, PagingError, PagingHandler, PagingMetaData, PagingResult,
    SMALL_FLUSH_THRESHOLD,
};

const ENTRY_COUNT: usize = 512;
// Bounded, allocation-free working set for repeated zero-copy I/O. A run
// describes a complete vector of frame numbers, never a probabilistic tag.
// Keep the inline working set small: the entire table travels with
// short-lived address spaces. An evicted stream is revalidated by walking
// the leaf on its next access. No entry is accepted on address alone.
const VERIFIED_RUNS: usize = 2;

const fn p4_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 27)) & (ENTRY_COUNT - 1)
}

const fn p3_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 18)) & (ENTRY_COUNT - 1)
}

const fn p2_index(vaddr: usize) -> usize {
    (vaddr >> (12 + 9)) & (ENTRY_COUNT - 1)
}

const fn p1_index(vaddr: usize) -> usize {
    (vaddr >> 12) & (ENTRY_COUNT - 1)
}

struct TableFrame {
    frame: PhysAddr,
    dirty: u32,
}

// Only valid across vacant-slot insertions. No data frame, mapping flags or
// vacancy information survives a call. An ordinary cursor invalidates all
// four entries before it can detach a table or renumber the ownership list.
#[derive(Clone, Copy)]
struct LeafHint {
    region: usize,
    frame: PhysAddr,
    owner: usize,
}

// Each bit covers sixteen 64-bit PTEs. Cleared entries can leave bits set.
// A range is always clipped to a single 512-entry table.
#[inline]
fn dirty_groups(first: usize, count: usize) -> u32 {
    debug_assert!(count > 0 && first + count <= ENTRY_COUNT);
    (u32::MAX << (first / 16)) & (u32::MAX >> (31 - (first + count - 1) / 16))
}

/// A generic page table struct for 64-bit platform.
///
/// It also tracks all intermediate level tables. They will be deallocated
/// When the [`PageTable64`] itself is dropped.
pub struct PageTable64<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> {
    root_paddr: PhysAddr,
    // Most short-lived processes need only a handful of intermediate
    // tables. Record their frames in allocation order, without a heap
    // allocation. None selects the recursive walk for larger trees.
    owned_tables: Option<ArrayVec<TableFrame, 24>>,
    root_dirty: u32,
    // One validity tag for the entire set keeps cursor invalidation cheap.
    leaves: Option<[LeafHint; 4]>,
    // Only the dense prefix [0, verified_len) is valid. Invalidating all
    // translations takes one store, independent of the number of streams.
    verified_len: u8,
    verified_next: u8,
    verified_epoch: u64,
    // Allocate slots in place on first use. A new address space need not
    // construct or move eight separate frame lists before its first I/O.
    verified: ArrayVec<(usize, ArrayVec<usize, 33>), VERIFIED_RUNS>,
    #[cfg(feature = "copy-from")]
    borrowed_entries: bitmaps::Bitmap<ENTRY_COUNT>,
    #[cfg(feature = "copy-from")]
    lent_subtrees: core::sync::atomic::AtomicBool,
    _phantom: PhantomData<(M, PTE, H)>,
}

impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> PageTable64<M, PTE, H> {
    /// Creates a new page table instance or returns the error.
    ///
    /// It will allocate a new page for the root page table.
    #[inline(always)]
    pub fn try_new() -> PagingResult<Self> {
        let root_paddr = Self::alloc_table()?;
        Ok(Self {
            root_paddr,
            owned_tables: Some(ArrayVec::new()),
            root_dirty: 0,
            leaves: None,
            verified_len: 0,
            verified_next: 0,
            verified_epoch: 1,
            verified: ArrayVec::new(),
            #[cfg(feature = "copy-from")]
            borrowed_entries: bitmaps::Bitmap::new(),
            #[cfg(feature = "copy-from")]
            lent_subtrees: core::sync::atomic::AtomicBool::new(false),
            _phantom: PhantomData,
        })
    }

    /// Returns the physical address of the root page table.
    pub const fn root_paddr(&self) -> PhysAddr {
        self.root_paddr
    }

    /// Queries the result of the mapping starting at `vaddr`.
    ///
    /// Returns the physical address of the target frame, mapping flags, and
    /// the page size.
    ///
    /// Returns [`Err(PagingError::NotMapped)`](PagingError::NotMapped) if the
    /// mapping is not present.
    pub fn query(&self, vaddr: M::VirtAddr) -> PagingResult<(PhysAddr, MappingFlags, PageSize)> {
        let (entry, size) = self.get_entry(vaddr)?;
        if !entry.is_present() {
            return Err(PagingError::NotMapped);
        }
        let off = size.align_offset(vaddr.into());
        Ok((entry.paddr().add(off), entry.flags(), size))
    }

    /// Monotonic epoch incremented whenever any software PTE edit cursor is created.
    #[inline(always)]
    pub fn verified_epoch(&self) -> u64 {
        self.verified_epoch
    }

    /// True if `[start, start + len * 4K)` resides in a single private leaf table.
    #[inline]
    pub fn is_private_leaf_4k(&self, start: M::VirtAddr, len: usize) -> bool {
        let addr = start.into();
        let mut private = len != 0 && len <= 33 && len <= ENTRY_COUNT - p1_index(addr);
        #[cfg(feature = "copy-from")]
        {
            let root_index = (addr >> (12 + 9 * (M::LEVELS - 1))) & (ENTRY_COUNT - 1);
            private &= !self.borrowed_entries.get(root_index)
                && !self.lent_subtrees.load(core::sync::atomic::Ordering::Acquire);
        }
        private
    }

    /// Check current user-readable, non-writable 4 KiB mappings against
    /// pinned physical frames without editing any PTE or retaining pointers.
    #[inline]
    pub fn matches_readonly_4k(&mut self, start: M::VirtAddr, frames: &[usize]) -> bool {
        let addr = start.into();
        // Shared subtrees may be edited through a different root. Never
        // retain a proof for them. Restrict this slot to one leaf table.
        let mut private = !frames.is_empty()
            && frames.len() <= 33
            && frames.len() <= ENTRY_COUNT - p1_index(addr);
        #[cfg(feature = "copy-from")]
        {
            let root_index = (addr >> (12 + 9 * (M::LEVELS - 1))) & (ENTRY_COUNT - 1);
            private &= !self.borrowed_entries.get(root_index)
                && !self.lent_subtrees.load(core::sync::atomic::Ordering::Acquire);
        }
        let used = self.verified_len as usize;
        // Preserve a direct hit for a single stream. The second slot is
        // often its other endpoint. Frame equality is still mandatory.
        if private && used != 0 {
            let same = |(va, pages): &(usize, ArrayVec<usize, 33>)|
                *va == addr && pages.as_slice() == frames;
            if same(&self.verified[0])
                || (used >= 2 && same(&self.verified[1]))
                || (used > 2 && self.verified[2..used].iter().any(same))
            {
                return true;
            }
        }
        if !self.walk_readonly_4k(start, frames) { return false; }
        if !private { return true; }
        let slot = if let Some(i) = self.verified[..used].iter().position(|(va, _)| *va == addr) {
            i
        } else if used < VERIFIED_RUNS {
            // Cursor invalidation resets only the valid prefix. Reuse
            // previously initialized storage, but never its old proof.
            if used == self.verified.len() {
                self.verified.push((0, ArrayVec::new()));
            }
            self.verified_len += 1;
            used
        } else {
            let i = self.verified_next as usize % VERIFIED_RUNS;
            self.verified_next = self.verified_next.wrapping_add(1);
            i
        };
        // Every slot, including a previously invalidated slot, is
        // overwritten in full under the exclusive address-space lock.
        let (va, cached) = &mut self.verified[slot];
        *va = addr;
        cached.clear();
        cached.try_extend_from_slice(frames).unwrap();
        true
    }

    /// Recheck the exact armed leaf words and private ownership. A read-only
    /// walk must not bump the version used to detect intervening PTE edits.
    #[inline]
    pub fn matches_exact_raw_ro_4k(
        &self,
        start: M::VirtAddr,
        expected_raw: &[u64],
        mut check_idx: impl FnMut(usize) -> bool,
    ) -> bool {
        let mut addr = start.into();
        if expected_raw.is_empty()
            || core::mem::size_of::<PTE>() != 8
            || core::mem::align_of::<PTE>() < core::mem::align_of::<u64>()
            || !PageSize::Size4K.is_aligned(addr)
            || expected_raw.len() > (usize::MAX - addr) / PAGE_SIZE_4K
        {
            return false;
        }
        let mut idx = 0;
        while idx < expected_raw.len() {
            let mut table = self.table_of(self.root_paddr);
            for level in (1..M::LEVELS).rev() {
                let i = (addr >> (12 + 9 * level)) & (ENTRY_COUNT - 1);
                let Ok(next) = self.next_table(&table[i]) else { return false };
                table = next;
            }
            let first = p1_index(addr);
            let count = (expected_raw.len() - idx).min(ENTRY_COUNT - first);
            let mut matches = |entry: &PTE, i: usize| {
                // SAFETY: supported PTEs are aligned, initialized 64-bit
                // words. Both size and alignment were checked above.
                let raw = unsafe { (entry as *const PTE).cast::<u64>().read() };
                raw == expected_raw[i] && check_idx(i)
            };
            // Amortize the loop overhead within one leaf table. Keep the
            // per-page callback order and stop at the first mismatch.
            let mut entries = &table[first..first + count];
            while let Some((group, rest)) = entries.split_first_chunk::<4>() {
                if !matches(&group[0], idx)
                    || !matches(&group[1], idx + 1)
                    || !matches(&group[2], idx + 2)
                    || !matches(&group[3], idx + 3)
                {
                    return false;
                }
                entries = rest;
                idx += 4;
            }
            for entry in entries {
                if !matches(entry, idx) {
                    return false;
                }
                idx += 1;
            }
            addr += count * PAGE_SIZE_4K;
        }
        true
    }

    fn walk_readonly_4k(&self, start: M::VirtAddr, mut frames: &[usize]) -> bool {
        let mut addr = start.into();
        if !PageSize::Size4K.is_aligned(addr)
            || frames.len() > (usize::MAX - addr) / PAGE_SIZE_4K
        {
            return false;
        }
        let read = MappingFlags::USER | MappingFlags::READ;
        while !frames.is_empty() {
            let mut table = self.table_of(self.root_paddr);
            for level in (1..M::LEVELS).rev() {
                let i = (addr >> (12 + 9 * level)) & (ENTRY_COUNT - 1);
                let Ok(next) = self.next_table(&table[i]) else { return false };
                table = next;
            }
            let i = p1_index(addr);
            let count = frames.len().min(ENTRY_COUNT - i);
            for (pte, &pa) in table[i..i + count].iter().zip(frames) {
                if !pte.is_present() || pte.paddr().as_usize() != pa
                    || (pte.flags() & (read | MappingFlags::WRITE)) != read
                {
                    return false;
                }
            }
            frames = &frames[count..];
            addr += count * PAGE_SIZE_4K;
        }
        true
    }

    /// Number of slots left in an existing leaf table, including this
    /// empty slot. An IRQ-off caller must not allocate another table.
    #[inline]
    pub fn vacant_leaf_capacity(&self, va: M::VirtAddr) -> usize {
        match self.get_entry(va) {
            Ok((entry, PageSize::Size4K)) if entry.is_unused() => ENTRY_COUNT - p1_index(va.into()),
            _ => 0,
        }
    }

    /// Find the next run of nonempty leaf entries in the page-aligned range
    /// `[start, end)`. Runs stop at the edge of a leaf table or a huge page.
    /// Entries with disabled permissions are included until explicitly cleared.
    pub fn next_occupied_run(
        &self,
        start: M::VirtAddr,
        end: M::VirtAddr,
    ) -> Option<(M::VirtAddr, M::VirtAddr)> {
        let mut addr = start.into();
        let end = end.into();
        assert!(addr.is_multiple_of(PAGE_SIZE_4K) && end.is_multiple_of(PAGE_SIZE_4K));

        'search: while addr < end {
            let mut frame = self.root_paddr;
            let mut table = self.table_of(frame);
            for level in (1..M::LEVELS).rev() {
                let shift = 12 + 9 * level;
                let index = (addr >> shift) & (ENTRY_COUNT - 1);
                let entry = &table[index];
                if entry.is_huge() || entry.paddr().as_usize() == 0 {
                    let boundary = (addr | ((1 << shift) - 1)).saturating_add(1).min(end);
                    if entry.is_huge() {
                        return Some((addr.into(), boundary.into()));
                    }
                    addr = boundary;
                    continue 'search;
                }
                frame = entry.paddr();
                table = self.table_of(frame);
            }

            let index = p1_index(addr);
            let count = ((end - addr) / PAGE_SIZE_4K).min(ENTRY_COUNT - index);
            let dirty = self.leaf_dirty(frame);
            if dirty == 0 {
                addr += count * PAGE_SIZE_4K;
                continue;
            }
            let leaves = &table[index..index + count];
            let mut off = 0usize;
            while off < count {
                let pte_idx = index + off;
                let g = pte_idx / 16;
                if (dirty & (1u32 << g)) == 0 {
                    off += (16 - (pte_idx & 15)).min(count - off);
                    continue;
                }
                if !leaves[off].is_unused() {
                    let run = leaves[off..]
                        .iter()
                        .take_while(|entry| !entry.is_unused())
                        .count();
                    let first = addr + off * PAGE_SIZE_4K;
                    return Some((first.into(), (first + run * PAGE_SIZE_4K).into()));
                }
                off += 1;
            }
            addr += count * PAGE_SIZE_4K;
        }
        None
    }

    /// Walk the page table recursively.
    ///
    /// When reaching a page table entry, call `pre_func` and `post_func` on the
    /// entry if they are provided. The max number of enumerations in one table
    /// is limited by `limit`. `pre_func` and `post_func` are called before and
    /// after recursively walking the page table.
    ///
    /// The arguments of `*_func` are:
    /// - Current level (starts with `0`): `usize`
    /// - The index of the entry in the current-level table: `usize`
    /// - The virtual address that is mapped to the entry: `M::VirtAddr`
    /// - The reference of the entry: [`&PTE`](GenericPTE)
    pub fn walk<F>(&self, limit: usize, pre_func: Option<&F>, post_func: Option<&F>)
    where
        F: Fn(usize, usize, M::VirtAddr, &PTE),
    {
        self.walk_recursive(
            self.table_of(self.root_paddr()),
            0,
            0.into(),
            limit,
            pre_func,
            post_func,
        )
    }

    /// Fill a vacant base-page slot in a private, existing leaf. Inserting
    /// into an unused slot cannot change any verified present mapping.
    #[inline]
    pub fn try_insert_4k(
        &mut self,
        va: M::VirtAddr,
        flags: MappingFlags,
        supply: impl FnOnce() -> Option<PhysAddr>,
    ) -> bool {
        let addr = va.into();
        if !PageSize::Size4K.is_aligned(addr) { return false; }
        if M::FLUSH_ON_MAP {
            return self.cursor().try_map_existing_4k(va, flags, supply);
        }
        #[cfg(feature = "copy-from")]
        if self.lent_subtrees.load(core::sync::atomic::Ordering::Acquire)
            || self.borrowed_entries.get((addr >> (12 + 9 * (M::LEVELS - 1))) & (ENTRY_COUNT - 1))
        {
            return self.cursor().try_map_existing_4k(va, flags, supply);
        }
        let region = addr >> 21;
        let slot = region & 3;
        let hint = match &self.leaves {
            Some(set) if set[slot].region == region => set[slot],
            _ => {
                let mut frame = self.root_paddr;
                for level in (1..M::LEVELS).rev() {
                    let index = (addr >> (12 + 9 * level)) & (ENTRY_COUNT - 1);
                    let entry = &self.table_of(frame)[index];
                    if entry.is_huge() || entry.paddr().as_usize() == 0 { return false; }
                    frame = entry.paddr();
                }
                let owner = if let Some(tables) = &self.owned_tables {
                    let Some(i) = tables.iter().rposition(|t| t.frame == frame) else {
                        return false;
                    };
                    i
                } else {
                    // Recursive teardown never recycles partially dirty tables.
                    0
                };
                let hint = LeafHint { region, frame, owner };
                // Seed all slots with this hint on the first miss. Full
                // region comparison keeps the other three slots cold.
                self.leaves.get_or_insert_with(|| [hint; 4])[slot] = hint;
                hint
            }
        };
        let index = p1_index(addr);
        let entry = &mut self.table_of_mut(hint.frame)[index];
        if !entry.is_unused() { return false; }
        if let Some(tables) = &mut self.owned_tables {
            debug_assert_eq!(tables[hint.owner].frame, hint.frame);
            tables[hint.owner].dirty |= 1 << (index / 16);
        }
        let Some(pa) = supply() else { return false };
        *entry = PTE::new_page(pa.align_down(PageSize::Size4K), flags, false);
        true
    }

    /// Return raw pointers for the single-CPU in-assembly anonymous store
    /// page-fault fast path: `(region, leaf_ptr, dirty_ptr, pte_flags)`.
    #[inline]
    pub fn leaf_hint_raw(
        &mut self,
        va: M::VirtAddr,
        flags: MappingFlags,
    ) -> Option<(usize, usize, usize, usize)> {
        if M::FLUSH_ON_MAP {
            return None;
        }
        let addr = va.into();
        #[cfg(feature = "copy-from")]
        if self.lent_subtrees.load(core::sync::atomic::Ordering::Acquire)
            || self.borrowed_entries.get((addr >> (12 + 9 * (M::LEVELS - 1))) & (ENTRY_COUNT - 1))
        {
            return None;
        }
        let region = addr >> 21;
        let slot = region & 3;
        let hint = self.leaves.as_ref().filter(|s| s[slot].region == region)?[slot];
        let leaf_ptr = H::phys_to_virt(hint.frame).as_usize();
        let dirty_ptr = match &mut self.owned_tables {
            Some(tables) => {
                debug_assert_eq!(tables[hint.owner].frame, hint.frame);
                core::ptr::addr_of_mut!(tables[hint.owner].dirty) as usize
            }
            None => 0,
        };
        let pte_flags = PTE::new_page(PhysAddr::from(0), flags, false).bits() as usize;
        Some((region, leaf_ptr, dirty_ptr, pte_flags))
    }

    /// Gets a cursor to modify the page table.
    ///
    /// The TLB will be flushed automatically when the cursor is dropped.
    #[inline(always)]
    pub fn cursor(&mut self) -> PageTable64Cursor<'_, M, PTE, H> {
        self.leaves = None;
        // Every software modification to a private leaf goes through a
        // cursor. Invalidate even if a caller will touch an unrelated range.
        self.verified_len = 0;
        self.verified_epoch = self.verified_epoch.wrapping_add(1);
        PageTable64Cursor::new(self)
    }
}

/// Clear a private base page, using block zeroing when available.
///
/// # Safety
/// `ptr` must point to a writable, exclusively owned 4 KiB page.
#[inline(never)]
pub unsafe fn zero_page_4k(ptr: *mut u8) {
    #[cfg(target_arch = "riscv64")]
    if crate::CBO_ZERO_64.load(core::sync::atomic::Ordering::Relaxed) && (ptr as usize).is_multiple_of(64) {
        // SAFETY: only complete, aligned blocks in an exclusively owned
        // page. The boot probe verified the exact granule and permissions.
        unsafe {
            core::arch::asm!(
                "2:",
                ".rept 8",
                ".word 0x0045200f", // cbo.zero (a0)
                "addi a0, a0, 64",
                ".endr",
                "bne a0, {end}, 2b",
                end = in(reg) ptr.add(PAGE_SIZE_4K),
                inout("a0") ptr => _,
                options(nostack),
            );
        }
        return;
    }
    #[cfg(target_arch = "loongarch64")]
    {
        // Straight-line 4 KiB LASX clear: eliminates 16 loop branches and
        // pointer increments using si12 offsets [0..2016] with one +2048 bump.
        let p = ptr as usize;
        unsafe {
            core::arch::asm!(
                "csrrd {crmd}, 0x0",
                "ori {tmp}, {crmd}, 0x4",
                "xori {tmp}, {tmp}, 0x4",
                "beq {crmd}, {tmp}, 9f",
                "csrwr {tmp}, 0x0",
                "9:",
                "csrrd {euen}, 0x2",
                "ori {tmp}, {euen}, 0x7",
                "beq {euen}, {tmp}, 10f",
                "csrwr {tmp}, 0x2",
                "10:",
                "addi.d $sp, $sp, -32",
                "xvst $xr0, $sp, 0",
                "xvxor.v $xr0, $xr0, $xr0",
                ".set _ofs, 0",
                ".rept 32",
                "xvst $xr0, {p}, _ofs",
                ".set _ofs, _ofs + 32",
                ".endr",
                "addi.d {p}, {p}, 1024",
                ".set _ofs, 0",
                ".rept 32",
                "xvst $xr0, {p}, _ofs",
                ".set _ofs, _ofs + 32",
                ".endr",
                "addi.d {p}, {p}, 1024",
                ".set _ofs, 0",
                ".rept 32",
                "xvst $xr0, {p}, _ofs",
                ".set _ofs, _ofs + 32",
                ".endr",
                "addi.d {p}, {p}, 1024",
                ".set _ofs, 0",
                ".rept 32",
                "xvst $xr0, {p}, _ofs",
                ".set _ofs, _ofs + 32",
                ".endr",
                "xvld $xr0, $sp, 0",
                "addi.d $sp, $sp, 32",
                "ori {tmp}, {euen}, 0x7",
                "beq {euen}, {tmp}, 11f",
                "csrwr {euen}, 0x2",
                "11:",
                "ori {tmp}, {crmd}, 0x4",
                "xori {tmp}, {tmp}, 0x4",
                "beq {crmd}, {tmp}, 12f",
                "csrwr {crmd}, 0x0",
                "12:",
                p = inout(reg) p => _,
                crmd = out(reg) _,
                euen = out(reg) _,
                tmp = out(reg) _,
                options(nostack),
            );
        }
        return;
    }
    #[cfg(not(target_arch = "loongarch64"))]
    unsafe { zero_page_prefix(ptr, PAGE_SIZE_4K) };
}

/// Clear a prefix of an unpublished page, preserving the remainder.
///
/// # Safety
/// The caller owns a writable, page-aligned 4 KiB frame at `ptr` and
/// `len` must be no greater than the frame size.
#[inline(always)]
pub unsafe fn zero_page_prefix(ptr: *mut u8, len: usize) {
    debug_assert!(len <= PAGE_SIZE_4K);
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if len >= 256 {
        let p = ptr as usize;
        let bulk = len & !255;
        let end = p + bulk;
        #[cfg(target_arch = "riscv64")]
        unsafe {
            core::arch::asm!(
                "2:",
                ".irp ofs,0,8,16,24,32,40,48,56,64,72,80,88,96,104,112,120,128,136,144,152,160,168,176,184,192,200,208,216,224,232,240,248",
                "sd zero, \\ofs({p})",
                ".endr",
                "addi {p}, {p}, 256",
                "bltu {p}, {end}, 2b",
                p = inout(reg) p => _, end = in(reg) end, options(nostack),
            );
        }
        #[cfg(target_arch = "loongarch64")]
        unsafe {
            core::arch::asm!(
                "csrrd {crmd}, 0x0",
                "ori {tmp}, {crmd}, 0x4",
                "xori {tmp}, {tmp}, 0x4",
                "beq {crmd}, {tmp}, 9f",
                "csrwr {tmp}, 0x0",
                "9:",
                "csrrd {euen}, 0x2",
                "ori {tmp}, {euen}, 0x7",
                "beq {euen}, {tmp}, 10f",
                "csrwr {tmp}, 0x2",
                "10:",
                "addi.d $sp, $sp, -32",
                "xvst $xr0, $sp, 0",
                "xvxor.v $xr0, $xr0, $xr0",
                "2:",
                ".irp ofs,0,32,64,96,128,160,192,224",
                "xvst $xr0, {p}, \\ofs",
                ".endr",
                "addi.d {p}, {p}, 256",
                "bltu {p}, {end}, 2b",
                "xvld $xr0, $sp, 0",
                "addi.d $sp, $sp, 32",
                "ori {tmp}, {euen}, 0x7",
                "beq {euen}, {tmp}, 11f",
                "csrwr {euen}, 0x2",
                "11:",
                "ori {tmp}, {crmd}, 0x4",
                "xori {tmp}, {tmp}, 0x4",
                "beq {crmd}, {tmp}, 12f",
                "csrwr {crmd}, 0x0",
                "12:",
                p = inout(reg) p => _,
                end = in(reg) end,
                crmd = out(reg) _,
                euen = out(reg) _,
                tmp = out(reg) _,
                options(nostack),
            );
        }
        if bulk < len {
            unsafe { core::ptr::write_bytes(ptr.add(bulk), 0, len - bulk) };
        }
        return;
    }
    unsafe { core::ptr::write_bytes(ptr, 0, len) };
}

// Private implements.
impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> PageTable64<M, PTE, H> {
    fn alloc_table() -> PagingResult<PhysAddr> {
        if let Some(paddr) = H::take_zeroed_table() {
            return Ok(paddr);
        }
        if let Some(paddr) = H::alloc_frame() {
            let ptr = H::phys_to_virt(paddr).as_mut_ptr();
            unsafe { zero_page_4k(ptr) };
            Ok(paddr)
        } else {
            Err(PagingError::NoMemory)
        }
    }

    // The inline list covers small, unshared trees. Mark one range per
    // mapping operation, including failed partial inserts. A borrowed subtree
    // is freed by its lender using the uncached recursive path.
    #[inline]
    fn leaf_dirty(&self, frame: PhysAddr) -> u32 {
        match &self.owned_tables {
            Some(tables) => tables
                .iter()
                .rev()
                .find(|t| t.frame == frame)
                .map_or(u32::MAX, |t| t.dirty),
            None => u32::MAX,
        }
    }

    #[inline]
    fn mark_written(&mut self, entry: &PTE, count: usize) {
        let Some(tables) = &mut self.owned_tables else { return };
        let ptr = entry as *const PTE as usize;
        let base = ptr & !(PAGE_SIZE_4K - 1);
        let bits = dirty_groups((ptr - base) / size_of::<PTE>(), count);
        if H::phys_to_virt(self.root_paddr).as_usize() == base {
            self.root_dirty |= bits;
        } else if let Some(table) = tables.iter_mut().rev()
            .find(|t| H::phys_to_virt(t.frame).as_usize() == base)
        {
            table.dirty |= bits;
        }
    }

    fn table_of<'a>(&self, paddr: PhysAddr) -> &'a [PTE] {
        let ptr = H::phys_to_virt(paddr).as_ptr() as _;
        unsafe { core::slice::from_raw_parts(ptr, ENTRY_COUNT) }
    }

    fn table_of_mut<'a>(&mut self, paddr: PhysAddr) -> &'a mut [PTE] {
        let ptr = H::phys_to_virt(paddr).as_mut_ptr() as _;
        unsafe { core::slice::from_raw_parts_mut(ptr, ENTRY_COUNT) }
    }

    fn next_table<'a>(&self, entry: &PTE) -> PagingResult<&'a [PTE]> {
        if entry.paddr().as_usize() == 0 {
            Err(PagingError::NotMapped)
        } else if entry.is_huge() {
            Err(PagingError::MappedToHugePage)
        } else {
            Ok(self.table_of(entry.paddr()))
        }
    }

    #[inline]
    fn next_table_mut<'a>(&mut self, entry: &PTE) -> PagingResult<&'a mut [PTE]> {
        if entry.paddr().as_usize() == 0 {
            Err(PagingError::NotMapped)
        } else if entry.is_huge() {
            Err(PagingError::MappedToHugePage)
        } else {
            Ok(self.table_of_mut(entry.paddr()))
        }
    }

    fn next_table_mut_or_create<'a>(
        &mut self,
        entry: &mut PTE,
        _addr: usize,
        detached: bool,
    ) -> PagingResult<&'a mut [PTE]> {
        if entry.is_unused() {
            let paddr = Self::alloc_table()?;
            // A borrowed kernel subtree can be reached by several roots.
            // Its owner alone is responsible for reclaiming its frames.
            #[cfg(feature = "copy-from")]
            let borrowed = self.borrowed_entries.get(
                (_addr >> (12 + 9 * (M::LEVELS - 1))) & (ENTRY_COUNT - 1),
            );
            #[cfg(not(feature = "copy-from"))]
            let borrowed = false;
            // A detached descriptor is the temporary used by split_2m.
            // Its parent slot was already dirty and every new PTE is written.
            if !detached {
                self.mark_written(entry, 1);
            }
            let dirty = if detached { u32::MAX } else { 0 };
            if !borrowed && let Some(tables) = &mut self.owned_tables
                && tables.try_push(TableFrame { frame: paddr, dirty }).is_err()
            {
                self.owned_tables = None;
            }
            *entry = GenericPTE::new_table(paddr);
            Ok(self.table_of_mut(paddr))
        } else {
            self.next_table_mut(entry)
        }
    }

    fn get_entry(&self, vaddr: M::VirtAddr) -> PagingResult<(&PTE, PageSize)> {
        let vaddr: usize = vaddr.into();
        let p3 = if M::LEVELS == 3 {
            self.table_of(self.root_paddr())
        } else if M::LEVELS == 4 {
            let p4 = self.table_of(self.root_paddr());
            let p4e = &p4[p4_index(vaddr)];
            self.next_table(p4e)?
        } else {
            unreachable!()
        };
        let p3e = &p3[p3_index(vaddr)];
        if p3e.is_huge() {
            return Ok((p3e, PageSize::Size1G));
        }

        let p2 = self.next_table(p3e)?;
        let p2e = &p2[p2_index(vaddr)];
        if p2e.is_huge() {
            return Ok((p2e, PageSize::Size2M));
        }

        let p1 = self.next_table(p2e)?;
        let p1e = &p1[p1_index(vaddr)];
        Ok((p1e, PageSize::Size4K))
    }

    #[inline]
    fn get_entry_mut(&mut self, vaddr: M::VirtAddr, remap: bool) -> PagingResult<(&mut PTE, PageSize)> {
        let vaddr: usize = vaddr.into();
        let p3 = if M::LEVELS == 3 {
            self.table_of_mut(self.root_paddr())
        } else if M::LEVELS == 4 {
            let p4 = self.table_of_mut(self.root_paddr());
            let p4e = &mut p4[p4_index(vaddr)];
            self.next_table_mut(p4e)?
        } else {
            unreachable!()
        };
        let p3e = &mut p3[p3_index(vaddr)];
        if p3e.is_huge() {
            return Ok((p3e, PageSize::Size1G));
        }

        let p2 = self.next_table_mut(p3e)?;
        let p2e = &mut p2[p2_index(vaddr)];
        if p2e.is_huge() {
            return Ok((p2e, PageSize::Size2M));
        }

        let p1 = self.next_table_mut(p2e)?;
        let p1e = &mut p1[p1_index(vaddr)];
        if remap && p1e.is_unused() {
            self.mark_written(p1e, 1);
        }
        Ok((p1e, PageSize::Size4K))
    }

    /// Walk once to the last-level table for a run of base pages.
    fn leaf_4k_mut(&mut self, addr: usize, writes: usize) -> PagingResult<&mut [PTE]> {
        let mut table = self.table_of_mut(self.root_paddr);
        for level in (1..M::LEVELS).rev() {
            let entry = &mut table[(addr >> (12 + 9 * level)) & (ENTRY_COUNT - 1)];
            table = if writes != 0 {
                self.next_table_mut_or_create(entry, addr, false)?
            } else {
                self.next_table_mut(entry)?
            };
        }
        if writes != 0 {
            let index = p1_index(addr);
            self.mark_written(&table[index], writes.min(ENTRY_COUNT - index));
        }
        Ok(table)
    }

    /// Return the mapped table slice (possibly with empty slots) and its
    /// first VA. Skip absent subtrees without scanning existing leaves twice.
    fn next_leaf_mut(
        &mut self,
        mut addr: usize,
        end: usize,
    ) -> PagingResult<Option<(usize, &mut [PTE], PageSize)>> {
        'walk: while addr < end {
            let mut table = self.table_of_mut(self.root_paddr);
            for level in (1..M::LEVELS).rev() {
                let shift = 12 + 9 * level;
                let entry = &mut table[(addr >> shift) & (ENTRY_COUNT - 1)];
                if entry.is_huge() {
                    if level == 1 && PageSize::Size2M.is_aligned(addr)
                        && end - addr >= PageSize::Size2M as usize
                    {
                        return Ok(Some((addr, core::slice::from_mut(entry), PageSize::Size2M)));
                    }
                    return Err(PagingError::MappedToHugePage);
                }
                let pa = entry.paddr();
                if pa.as_usize() == 0 {
                    addr = (addr | ((1 << shift) - 1)).saturating_add(1);
                    continue 'walk;
                }
                table = self.table_of_mut(pa);
            }
            let index = p1_index(addr);
            let count = ((end - addr) / PAGE_SIZE_4K).min(ENTRY_COUNT - index);
            return Ok(Some((addr, &mut table[index..index + count], PageSize::Size4K)));
        }
        Ok(None)
    }

    fn get_entry_mut_or_create(
        &mut self,
        vaddr: M::VirtAddr,
        page_size: PageSize,
    ) -> PagingResult<&mut PTE> {
        let vaddr: usize = vaddr.into();
        let p3 = if M::LEVELS == 3 {
            self.table_of_mut(self.root_paddr())
        } else if M::LEVELS == 4 {
            let p4 = self.table_of_mut(self.root_paddr());
            let p4e = &mut p4[p4_index(vaddr)];
            self.next_table_mut_or_create(p4e, vaddr, false)?
        } else {
            unreachable!()
        };
        let p3e = &mut p3[p3_index(vaddr)];
        if page_size == PageSize::Size1G {
            self.mark_written(p3e, 1);
            return Ok(p3e);
        }

        let p2 = self.next_table_mut_or_create(p3e, vaddr, false)?;
        let p2e = &mut p2[p2_index(vaddr)];
        if page_size == PageSize::Size2M {
            self.mark_written(p2e, 1);
            return Ok(p2e);
        }

        let p1 = self.next_table_mut_or_create(p2e, vaddr, false)?;
        let p1e = &mut p1[p1_index(vaddr)];
        self.mark_written(p1e, 1);
        Ok(p1e)
    }

    fn walk_recursive<F>(
        &self,
        table: &[PTE],
        level: usize,
        start_vaddr: M::VirtAddr,
        limit: usize,
        pre_func: Option<&F>,
        post_func: Option<&F>,
    ) where
        F: Fn(usize, usize, M::VirtAddr, &PTE),
    {
        let start_vaddr_usize: usize = start_vaddr.into();
        let mut n = 0;
        for (i, entry) in table.iter().enumerate() {
            let vaddr_usize = start_vaddr_usize + (i << (12 + (M::LEVELS - 1 - level) * 9));
            let vaddr = vaddr_usize.into();

            if entry.is_present() {
                if let Some(func) = pre_func {
                    func(level, i, vaddr, entry);
                }
                if level < M::LEVELS - 1
                    && !entry.is_huge()
                    && let Ok(table) = self.next_table(entry)
                {
                    self.walk_recursive(table, level + 1, vaddr, limit, pre_func, post_func);
                }
                if let Some(func) = post_func {
                    func(level, i, vaddr, entry);
                }
                n += 1;
                if n >= limit {
                    break;
                }
            }
        }
    }

    fn dealloc_tree(&self, table_paddr: PhysAddr, level: usize) {
        // don't free the entries in last level, they are not array.
        if level < M::LEVELS - 1 {
            for entry in self.table_of(table_paddr) {
                if self.next_table(entry).is_ok() {
                    self.dealloc_tree(entry.paddr(), level + 1);
                }
            }
        }
        H::dealloc_frame(table_paddr);
    }
}

impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> Drop for PageTable64<M, PTE, H> {
    fn drop(&mut self) {
        // The LoongArch refill cache references intermediate frames directly.
        // Retire the owner before either reclamation strategy frees a frame.
        #[cfg(all(target_arch = "loongarch64", feature = "la-walk-cache"))]
        M::root_released(self.root_paddr());
        #[cfg(feature = "copy-from")]
        if *self.lent_subtrees.get_mut() {
            // Borrowers may have extended a subtree via a different root.
            self.owned_tables = None;
        }
        if let Some(tables) = &self.owned_tables {
            // Children are allocated after their parents. Leaf data frames
            // have already been handled by the owning mapping backend.
            for table in tables.iter().rev() {
                // SAFETY: this inactive root exclusively owns these frames.
                // Every installation has already marked its group.
                unsafe { H::recycle_table(table.frame, table.dirty) };
            }
        } else {
            let root = self.table_of(self.root_paddr);
            #[allow(unused_variables)]
            for (i, entry) in root.iter().enumerate() {
                #[cfg(feature = "copy-from")]
                if self.borrowed_entries.get(i) {
                    continue;
                }
                if self.next_table(entry).is_ok() {
                    self.dealloc_tree(entry.paddr(), 1);
                }
            }
        }
        #[cfg(not(all(target_arch = "loongarch64", feature = "la-walk-cache")))]
        M::root_released(self.root_paddr());
        if self.owned_tables.is_some() {
            // SAFETY: the root is retired and copy_from marks borrowed slots.
            unsafe { H::recycle_table(self.root_paddr(), self.root_dirty) };
        } else {
            H::dealloc_frame(self.root_paddr());
        }
    }
}

// The inline array remains in one place across the first insertion
// and repeated flushes. Only the initialized prefix is ever read.
struct PendingFlush<M: PagingMetaData> {
    addrs: ArrayVec<M::VirtAddr, SMALL_FLUSH_THRESHOLD>,
    full: bool,
}

/// A cursor created by [`PageTable64::cursor`] to modify the page table.
pub struct PageTable64Cursor<'a, M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> {
    inner: &'a mut PageTable64<M, PTE, H>,
    flusher: PendingFlush<M>,
}

impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> Deref
    for PageTable64Cursor<'_, M, PTE, H>
{
    type Target = PageTable64<M, PTE, H>;

    fn deref(&self) -> &PageTable64<M, PTE, H> {
        self.inner
    }
}

impl<'a, M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> PageTable64Cursor<'a, M, PTE, H> {
    #[inline(always)]
    fn new(inner: &'a mut PageTable64<M, PTE, H>) -> Self {
        Self {
            inner,
            flusher: PendingFlush { addrs: ArrayVec::new(), full: false },
        }
    }

    fn push(&mut self, vaddr: M::VirtAddr) {
        Self::queue_flush(&mut self.flusher, vaddr);
    }

    #[inline]
    fn queue_flush(flusher: &mut PendingFlush<M>, vaddr: M::VirtAddr) {
        if !flusher.full && flusher.addrs.try_push(vaddr).is_err() {
            flusher.full = true;
        }
    }

    /// Maps a virtual page to a physical frame with the given `page_size`
    /// and mapping `flags`.
    ///
    /// The virtual page starts at `vaddr`, and the physical frame starts at
    /// `target`. If the `target` is not aligned to the `page_size`, it will be
    /// aligned down automatically.
    ///
    /// Returns [`Err(PagingError::AlreadyMapped)`](PagingError::AlreadyMapped)
    /// if the mapping is already present.
    pub fn map(
        &mut self,
        vaddr: M::VirtAddr,
        target: PhysAddr,
        page_size: PageSize,
        flags: MappingFlags,
    ) -> PagingResult {
        // `vaddr` does not need to be page-aligned here; `get_entry_mut_or_create`
        // internally maps `vaddr` to its corresponding page table entry (PTE).
        let entry = self.inner.get_entry_mut_or_create(vaddr, page_size)?;
        if !entry.is_unused() {
            return Err(PagingError::AlreadyMapped);
        }
        *entry = GenericPTE::new_page(target.align_down(page_size), flags, page_size.is_huge());
        if M::FLUSH_ON_MAP {
            self.push(vaddr);
        }
        Ok(())
    }

    /// Install a user superpage only in a vacant range. An empty bottom
    /// table can remain after a previous split and complete unmap.
    pub fn try_map_2m(
        &mut self,
        va: M::VirtAddr,
        flags: MappingFlags,
        allocate: impl FnOnce() -> Option<PhysAddr>,
    ) -> PagingResult {
        let addr: usize = va.into();
        if !PageSize::Size2M.is_aligned(addr) || !flags.contains(MappingFlags::USER) {
            return Err(PagingError::NotAligned);
        }
        #[cfg(feature = "copy-from")]
        if self.inner.borrowed_entries.get((addr >> (12 + 9 * (M::LEVELS - 1))) & (ENTRY_COUNT - 1)) {
            return Err(PagingError::AlreadyMapped);
        }
        let old = *self.inner.get_entry_mut_or_create(va, PageSize::Size2M)?;
        if !old.is_unused() {
            if old.is_huge() || self.inner.next_table(&old)?.iter().any(|e| !e.is_unused()) {
                return Err(PagingError::AlreadyMapped);
            }
            let table = old.paddr();
            self.inner.get_entry_mut_or_create(va, PageSize::Size2M)?.clear();
            self.request_root_flush();
            self.flush();
            if let Some(owned) = &mut self.inner.owned_tables {
                let i = owned.iter().position(|t| t.frame == table).unwrap();
                owned.remove(i);
            }
            H::dealloc_frame(table);
        }
        let entry = self.inner.get_entry_mut_or_create(va, PageSize::Size2M)?;
        let pa = allocate().ok_or(PagingError::NoMemory)?;
        assert!(pa.is_aligned(PageSize::Size2M));
        *entry = PTE::new_page(pa, flags, true);
        if M::FLUSH_ON_MAP {
            self.push(va);
        }
        Ok(())
    }

    /// Demote a 2 MiB mapping without changing any data frame or permission.
    /// Build the complete table off-tree so allocation failure is atomic.
    pub fn split_2m(&mut self, va: M::VirtAddr) -> PagingResult {
        let (entry, size) = self.inner.get_entry_mut(va, false)?;
        if size != PageSize::Size2M || !entry.is_present() {
            return Err(PagingError::NotMapped);
        }
        let base = entry.paddr();
        let flags = entry.flags();
        let mut descriptor = *entry;
        descriptor.clear();
        let table = self.inner.next_table_mut_or_create(&mut descriptor, va.into(), true)?;
        for (i, leaf) in table.iter_mut().enumerate() {
            *leaf = PTE::new_page(base.add(i * PAGE_SIZE_4K), flags, false);
        }
        *self.inner.get_entry_mut(va, false)?.0 = descriptor;
        // A cached huge translation must disappear before changing one PTE.
        self.request_root_flush();
        self.flush();
        Ok(())
    }

    /// Map one base page without allocating page tables. Only invoke the
    /// supplier after checking that the slot is vacant, with no fallible
    /// operation left once a frame has been supplied.
    #[inline]
    pub fn try_map_existing_4k(
        &mut self,
        va: M::VirtAddr,
        flags: MappingFlags,
        supply: impl FnOnce() -> Option<PhysAddr>,
    ) -> bool {
        if !PageSize::Size4K.is_aligned(va.into()) { return false; }
        // Mark the target group for clearing on table reuse. A supplier
        // miss may conservatively mark an empty slot, never a live PTE.
        let Ok((entry, PageSize::Size4K)) = self.inner.get_entry_mut(va, true) else {
            return false;
        };
        if !entry.is_unused() { return false; }
        let Some(pa) = supply() else { return false };
        *entry = GenericPTE::new_page(pa.align_down(PageSize::Size4K), flags, false);
        if M::FLUSH_ON_MAP { self.push(va); }
        true
    }

    /// Maps up to `max_pages` contiguous 4K pages starting at `vaddr` within
    /// a single leaf page table, stopping before any already-mapped entry.
    pub fn map_4k_run(
        &mut self,
        vaddr: M::VirtAddr,
        max_pages: usize,
        flags: MappingFlags,
        mut alloc_zeroed_frame: impl FnMut() -> Option<PhysAddr>,
    ) -> PagingResult<usize> {
        let vaddr_usize: usize = vaddr.into();
        if max_pages == 0 || !PageSize::Size4K.is_aligned(vaddr_usize) {
            return Err(PagingError::NotAligned);
        }
        let p1 = self.inner.leaf_4k_mut(vaddr_usize, max_pages)?;
        let idx = p1_index(vaddr_usize);
        let avail = (ENTRY_COUNT - idx).min(max_pages);
        let mut mapped = 0;
        let mut template = PTE::new_page(PhysAddr::from(0), flags, false);
        // Use one counter for the PTE offset, flush address and prefix
        // length. Neither a hole nor an occupied slot consumes a frame.
        let slots = &mut p1[idx..idx + avail];
        while mapped < slots.len() {
            let entry = &mut slots[mapped];
            if !entry.is_unused() {
                if mapped == 0 {
                    return Err(PagingError::AlreadyMapped);
                }
                break;
            }
            let Some(frame) = alloc_zeroed_frame() else {
                if mapped == 0 {
                    return Err(PagingError::NoMemory);
                }
                break;
            };
            template.set_paddr(frame.align_down(PageSize::Size4K));
            *entry = template;
            if M::FLUSH_ON_MAP {
                Self::queue_flush(&mut self.flusher, (vaddr_usize + mapped * PAGE_SIZE_4K).into());
            }
            mapped += 1;
        }
        Ok(mapped)
    }

    /// Bound a sparse edit by a number of leaf slots. Skip empty subtrees
    /// and keep a huge mapping indivisible, including a protected one.
    pub fn leaf_batch_end(
        &mut self,
        start: M::VirtAddr,
        end: M::VirtAddr,
        max_entries: usize,
    ) -> PagingResult<M::VirtAddr> {
        debug_assert!(max_entries > 0);
        let Some((base, entries, size)) = self.inner.next_leaf_mut(start.into(), end.into())? else {
            return Ok(end);
        };
        Ok((base + entries.len().min(max_entries) * size as usize).into())
    }

    /// Share resident base pages and intact 2 MiB leaves with a fresh child. Both address spaces must
    /// be exclusively held. The error VA excludes the failing slot, so the
    /// caller can release exactly the prefix already installed in the child.
    pub fn share_cow_range(
        &mut self,
        child: &mut PageTable64Cursor<'_, M, PTE, H>,
        start: M::VirtAddr,
        end: M::VirtAddr,
        flags: MappingFlags,
        mut retain: impl FnMut(PhysAddr, PageSize) -> PagingResult,
    ) -> Result<(), (M::VirtAddr, PagingError)> {
        let mut addr = start.into();
        let limit = end.into();
        if !PageSize::Size4K.is_aligned(addr) || !PageSize::Size4K.is_aligned(limit) {
            return Err((start, PagingError::NotAligned));
        }
        let flags = flags - MappingFlags::WRITE;
        while let Some((base, src, size)) = self.inner.next_leaf_mut(addr, limit)
            .map_err(|err| (addr.into(), err))?
        {
            addr = base + src.len() * size as usize;
            if size == PageSize::Size2M {
                let va = base.into();
                let dst = child.inner.get_entry_mut_or_create(va, size)
                    .map_err(|err| (va, err))?;
                if !dst.is_unused() {
                    return Err((va, PagingError::AlreadyMapped));
                }
                let entry = &mut src[0];
                retain(entry.paddr(), size).map_err(|err| (va, err))?;
                if entry.flags().contains(MappingFlags::WRITE) {
                    entry.set_flags(flags, true);
                    Self::queue_flush(&mut self.flusher, va);
                }
                *dst = PTE::new_page(entry.paddr(), flags, true);
                if M::FLUSH_ON_MAP {
                    Self::queue_flush(&mut child.flusher, va);
                }
                continue;
            }
            // An untouched VMA can share a leaf table with another mapping.
            // Allocate the child's table only after seeing a resident page.
            // Large sparse stacks and ELF segments often have whole runs
            // of empty slots at either edge. Inspect the PTEs themselves,
            // without relying on table ownership or a cached occupancy map.
            let mut first = 0;
            let mut last = src.len();
            if last >= 16 {
                while let Some(line) = src[first..].first_chunk::<8>() {
                    if line.iter().fold(0, |bits, e| bits | e.bits()) != 0 {
                        break;
                    }
                    first += 8;
                }
                while let Some(line) = src[first..last].last_chunk::<8>() {
                    if line.iter().fold(0, |bits, e| bits | e.bits()) != 0 {
                        break;
                    }
                    last -= 8;
                }
            }
            let Some(offset) = src[first..last].iter().position(|pte| pte.is_present()) else {
                continue;
            };
            first += offset;
            // Only the child slots in this window can be written. The outer
            // cursor still advances across the complete original leaf.
            let base_va = base + first * PAGE_SIZE_4K;
            let count = last - first;
            let index = p1_index(base_va);
            let dst = child.inner.leaf_4k_mut(base_va, count)
                .map_err(|err| (base.into(), err))?;
            let dst_slice = &mut dst[index..index + count];
            for (i, (entry, slot)) in src[first..last].iter_mut().zip(dst_slice.iter_mut()).enumerate() {
                if !entry.is_present() {
                    continue;
                }
                let va: M::VirtAddr = (base_va + i * PAGE_SIZE_4K).into();
                if !slot.is_unused() {
                    return Err((va, PagingError::AlreadyMapped));
                }
                let frame = entry.paddr();
                retain(frame, size).map_err(|err| (va, err))?;
                if entry.flags().contains(MappingFlags::WRITE) {
                    entry.set_flags(flags, false);
                    Self::queue_flush(&mut self.flusher, va);
                }
                *slot = PTE::new_page(frame, flags, false);
                if M::FLUSH_ON_MAP {
                    Self::queue_flush(&mut child.flusher, va);
                }
            }
        }
        Ok(())
    }

    /// Visit the consecutive resident 4 KiB prefix, walking each leaf
    /// table only once. Stop at a hole, a huge page, or the first entry
    /// rejected by the callback. Unchanged entries need no invalidation.
    /// As with remap, retire displaced frames only after flushing the cursor.
    #[inline]
    pub fn update_present_4k(
        &mut self,
        start: M::VirtAddr,
        end: M::VirtAddr,
        mut update: impl FnMut(PhysAddr, MappingFlags) -> Option<(PhysAddr, MappingFlags)>,
    ) {
        let mut addr = start.into();
        let limit = end.into();
        if !PageSize::Size4K.is_aligned(addr) || !PageSize::Size4K.is_aligned(limit) {
            return;
        }
        while let Ok(Some((base, entries, PageSize::Size4K))) = self.inner.next_leaf_mut(addr, limit) {
            if base != addr { break; }
            for entry in entries {
                if !entry.is_present() { return; }
                let old = entry.paddr();
                let flags = entry.flags();
                let Some((new, perm)) = update(old, flags) else { return };
                if old != new || flags != perm {
                    entry.set_paddr(new);
                    entry.set_flags(perm, false);
                    Self::queue_flush(&mut self.flusher, addr.into());
                }
                addr += PAGE_SIZE_4K;
            }
        }
    }

    /// Visit contiguous present 4 KiB user-writable physical runs covering
    /// `[start, end)` in a single leaf-table traversal. Returns `true` if the
    /// entire range was visited, or `false` if it stopped early (unmapped,
    /// non-4K, read-only, or caller returned `false`).
    #[inline]
    pub fn visit_user_writable_4k_runs(
        &mut self,
        start: M::VirtAddr,
        end: M::VirtAddr,
        mut visit: impl FnMut(PhysAddr, usize) -> bool,
    ) -> bool {
        let mut addr = start.into();
        let limit = end.into();
        if addr >= limit {
            return true;
        }
        let required = MappingFlags::USER | MappingFlags::WRITE;
        let mut run_pa = 0usize;
        let mut run_len = 0usize;
        while addr < limit {
            let page = addr & !(PAGE_SIZE_4K - 1);
            let page_end = (limit + (PAGE_SIZE_4K - 1)) & !(PAGE_SIZE_4K - 1);
            let Ok(Some((base, entries, PageSize::Size4K))) =
                self.inner.next_leaf_mut(page, page_end)
            else {
                if run_len > 0 {
                    let _ = visit(PhysAddr::from(run_pa), run_len);
                }
                return false;
            };
            if base != page {
                if run_len > 0 {
                    let _ = visit(PhysAddr::from(run_pa), run_len);
                }
                return false;
            }
            for entry in entries {
                if addr >= limit {
                    break;
                }
                if !entry.is_present() || !entry.flags().contains(required) {
                    if run_len > 0 {
                        let _ = visit(PhysAddr::from(run_pa), run_len);
                    }
                    return false;
                }
                let off = addr & (PAGE_SIZE_4K - 1);
                let avail = (PAGE_SIZE_4K - off).min(limit - addr);
                let pa = entry.paddr().as_usize() + off;
                if run_len == 0 {
                    run_pa = pa;
                    run_len = avail;
                } else if run_pa + run_len == pa {
                    run_len += avail;
                } else {
                    if !visit(PhysAddr::from(run_pa), run_len) {
                        return false;
                    }
                    run_pa = pa;
                    run_len = avail;
                }
                addr += avail;
            }
        }
        if run_len > 0 && !visit(PhysAddr::from(run_pa), run_len) {
            return false;
        }
        true
    }

    /// Check that `[start, start + expected.len() * 4K)` is continuously mapped
    /// with 4 KiB read-only user-readable entries matching `expected` physical
    /// addresses and satisfying `check_pa`.
    #[inline]
    pub fn matches_exact_ro_4k(
        &mut self,
        start: M::VirtAddr,
        expected: &[usize],
        mut check_pa: impl FnMut(PhysAddr) -> bool,
    ) -> bool {
        if expected.is_empty() {
            return true;
        }
        let mut addr = start.into();
        if !PageSize::Size4K.is_aligned(addr) {
            return false;
        }
        let limit = addr + expected.len() * PAGE_SIZE_4K;
        let required = MappingFlags::USER | MappingFlags::READ;
        let mut idx = 0usize;
        while let Ok(Some((base, entries, PageSize::Size4K))) = self.inner.next_leaf_mut(addr, limit) {
            if base != addr {
                return false;
            }
            for entry in entries {
                if idx >= expected.len() {
                    return true;
                }
                if !entry.is_present() {
                    return false;
                }
                let flags = entry.flags();
                if !flags.contains(required) || flags.contains(MappingFlags::WRITE) {
                    return false;
                }
                let pa = entry.paddr();
                if pa.as_usize() != expected[idx] || !check_pa(pa) {
                    return false;
                }
                idx += 1;
                addr += PAGE_SIZE_4K;
            }
        }
        idx == expected.len()
    }

    /// Write-protect `[start, end)` 4 KiB entries, recording both the new raw
    /// 64-bit PTE value and physical address for each entry.
    #[inline]
    pub fn arm_exact_ro_4k(
        &mut self,
        start: M::VirtAddr,
        end: M::VirtAddr,
        out_raw: &mut [u64],
        out_pa: &mut [usize],
        mut check_pa: impl FnMut(PhysAddr) -> bool,
    ) -> usize {
        if core::mem::size_of::<PTE>() != 8 {
            return 0;
        }
        let mut addr = start.into();
        let limit = end.into();
        if !PageSize::Size4K.is_aligned(addr) || !PageSize::Size4K.is_aligned(limit) {
            return 0;
        }
        let required = MappingFlags::USER | MappingFlags::READ;
        let mut idx = 0usize;
        while let Ok(Some((base, entries, PageSize::Size4K))) = self.inner.next_leaf_mut(addr, limit) {
            if base != addr {
                break;
            }
            for entry in entries {
                if idx >= out_raw.len() || idx >= out_pa.len() || !entry.is_present() {
                    return idx;
                }
                let old = entry.paddr();
                let flags = entry.flags();
                if !flags.contains(required) || !check_pa(old) {
                    return idx;
                }
                if flags.contains(MappingFlags::WRITE) {
                    entry.set_flags(flags - MappingFlags::WRITE, false);
                    Self::queue_flush(&mut self.flusher, addr.into());
                }
                // SAFETY: `size_of::<PTE>() == 8` checked above.
                let raw = unsafe { (entry as *const PTE).cast::<u64>().read() };
                out_raw[idx] = raw;
                out_pa[idx] = old.as_usize();
                idx += 1;
                addr += PAGE_SIZE_4K;
            }
        }
        idx
    }

    /// Check a previous read-only mapping without changing its contents.
    #[inline]
    pub fn matches_exact_raw_ro_4k(
        &self,
        start: M::VirtAddr,
        expected_raw: &[u64],
        check_idx: impl FnMut(usize) -> bool,
    ) -> bool {
        self.inner.matches_exact_raw_ro_4k(start, expected_raw, check_idx)
    }

    /// Remaps the mapping starting at `vaddr`, updates both the physical
    /// address and flags.
    ///
    /// Returns the page size of the mapping.
    ///
    /// Returns [`Err(PagingError::NotMapped)`](PagingError::NotMapped) if the
    /// intermediate level tables of the mapping is not present.
    pub fn remap(
        &mut self,
        vaddr: M::VirtAddr,
        paddr: PhysAddr,
        flags: MappingFlags,
    ) -> PagingResult<PageSize> {
        let (entry, size) = self.inner.get_entry_mut(vaddr, true)?;
        entry.set_paddr(paddr);
        entry.set_flags(flags, size.is_huge());
        self.push(vaddr);
        Ok(size)
    }

    /// Updates the flags of the mapping starting at `vaddr`.
    ///
    /// Returns the page size of the mapping.
    ///
    /// Returns [`Err(PagingError::NotMapped)`](PagingError::NotMapped) if the
    /// mapping is not present.
    pub fn protect(&mut self, vaddr: M::VirtAddr, flags: MappingFlags) -> PagingResult<PageSize> {
        let (entry, size) = self.inner.get_entry_mut(vaddr, false)?;
        if !entry.is_present() {
            return Err(PagingError::NotMapped);
        }
        entry.set_flags(flags, size.is_huge());
        self.push(vaddr);
        Ok(size)
    }

    /// Update present leaves in a sparse range in place. The callback can
    /// withhold write access for shared COW frames. Like unmap_mixed_range,
    /// callers must split partial huge pages before entering this walk.
    pub fn protect_mixed_range(
        &mut self,
        start: M::VirtAddr,
        end: M::VirtAddr,
        mut flags_for: impl FnMut(PhysAddr, PageSize) -> MappingFlags,
    ) -> PagingResult {
        let mut addr = start.into();
        let limit = end.into();
        if !PageSize::Size4K.is_aligned(addr) || !PageSize::Size4K.is_aligned(limit) {
            return Err(PagingError::NotAligned);
        }
        while let Some((base, entries, size)) = self.inner.next_leaf_mut(addr, limit)? {
            for (i, entry) in entries.iter_mut().enumerate() {
                if entry.is_present() {
                    let flags = flags_for(entry.paddr(), size);
                    entry.set_flags(flags, size.is_huge());
                    Self::queue_flush(&mut self.flusher, (base + i * size as usize).into());
                }
            }
            addr = base + entries.len() * size as usize;
        }
        Ok(())
    }

    /// Clear a possibly sparse range of base pages. Visit an existing leaf
    /// just once, even when occupied slots alternate with holes. On a missing
    /// level, skip the entire gap using the sparse page-table walk.
    pub fn unmap_4k_range(
        &mut self,
        start: M::VirtAddr,
        end: M::VirtAddr,
        on_unmap: impl FnMut(PhysAddr),
    ) -> PagingResult {
        self.unmap_mixed_range(start, end, on_unmap, None)
    }

    /// Unmap base pages whose frames remain owned by an external object.
    /// No frame release callback is needed, even for a fully populated leaf.
    pub fn unmap_borrowed_4k_range(
        &mut self,
        start: M::VirtAddr,
        end: M::VirtAddr,
    ) -> PagingResult {
        self.unmap_mixed_inner::<true>(start, end, |_| {}, None)
    }

    /// As for unmap_4k_range, with an optional callback for each complete
    /// 2 MiB leaf. Reject partial huge leaves before clearing their PTE.
    pub fn unmap_mixed_range(
        &mut self,
        start: M::VirtAddr,
        end: M::VirtAddr,
        on_unmap: impl FnMut(PhysAddr),
        on_huge: Option<&mut dyn FnMut(PhysAddr)>,
    ) -> PagingResult {
        self.unmap_mixed_inner::<false>(start, end, on_unmap, on_huge)
    }

    fn unmap_mixed_inner<const BORROWED: bool>(
        &mut self,
        start: M::VirtAddr,
        end: M::VirtAddr,
        mut on_unmap: impl FnMut(PhysAddr),
        mut on_huge: Option<&mut dyn FnMut(PhysAddr)>,
    ) -> PagingResult {
        let mut addr: usize = start.into();
        let limit: usize = end.into();
        if !PageSize::Size4K.is_aligned(addr) || !PageSize::Size4K.is_aligned(limit) {
            return Err(PagingError::NotAligned);
        }
        while let Some((base, entries, size)) = self.inner.next_leaf_mut(addr, limit)? {
            if size == PageSize::Size2M {
                let release = on_huge.as_mut().ok_or(PagingError::MappedToHugePage)?;
                let frame = entries[0].paddr();
                entries[0].clear();
                Self::queue_flush(&mut self.flusher, base.into());
                release(frame);
            } else if BORROWED
                && entries.get(..=crate::SMALL_FLUSH_THRESHOLD)
                    .is_some_and(|head| head.iter().all(|pte| pte.is_present()))
            {
                // More present entries than the entire flush queue can hold.
                // The original loop would inevitably select the same root
                // flush. Do not decode frame addresses or stage individual VAs.
                self.flusher.full = true;
                // Empty slots already contain zero. With no frame callback
                // and a full flush pending, clearing holes is idempotent.
                for entry in entries.iter_mut() {
                    entry.clear();
                }
            } else {
                Self::clear_leaf(&mut self.flusher, base, entries, &mut on_unmap);
            }
            addr = base + entries.len() * size as usize;
        }
        Ok(())
    }

    /// Unmaps up to `max_pages` contiguous 4K slots starting at `vaddr` within
    /// a single leaf page table, calling `on_unmap` with each present physical frame.
    pub fn unmap_4k_run(
        &mut self,
        vaddr: M::VirtAddr,
        max_pages: usize,
        mut on_unmap: impl FnMut(PhysAddr),
    ) -> PagingResult<usize> {
        let vaddr_usize: usize = vaddr.into();
        if max_pages == 0 || !PageSize::Size4K.is_aligned(vaddr_usize) {
            return Err(PagingError::NotAligned);
        }
        let p1 = self.inner.leaf_4k_mut(vaddr_usize, 0)?;
        let idx = p1_index(vaddr_usize);
        let avail = (ENTRY_COUNT - idx).min(max_pages);
        Self::clear_leaf(&mut self.flusher, vaddr_usize, &mut p1[idx..idx + avail], &mut on_unmap);
        Ok(avail)
    }

    fn clear_leaf(
        flusher: &mut PendingFlush<M>,
        base: usize,
        entries: &mut [PTE],
        on_unmap: &mut impl FnMut(PhysAddr),
    ) {
        // Skip empty 8-PTE cache lines anywhere in the leaf table (stacks and
        // sparse ELF data segments have large untouched holes).
        let mut need_push = !flusher.full;
        let mut i = 0usize;
        let len = entries.len();
        while i < len {
            if entries[i].is_unused() {
                if let Some(group) = entries[i..].first_chunk::<8>() {
                    if group.iter().all(|e| e.is_unused()) {
                        i += 8;
                        continue;
                    }
                } else {
                    i += 1;
                    continue;
                }
            }
            let entry = &mut entries[i];
            if entry.is_present() {
                let frame = entry.paddr();
                entry.clear();
                on_unmap(frame);
                if need_push {
                    Self::queue_flush(flusher, (base + i * PAGE_SIZE_4K).into());
                    need_push = !flusher.full;
                }
            } else if !entry.is_unused() {
                entry.clear();
            }
            i += 1;
        }
    }

    /// Unmaps the mapping starting at `vaddr`.
    ///
    /// Returns [`Err(PagingError::NotMapped)`](PagingError::NotMapped) if the
    /// mapping is not present.
    pub fn unmap(
        &mut self,
        vaddr: M::VirtAddr,
    ) -> PagingResult<(PhysAddr, MappingFlags, PageSize)> {
        let (entry, size) = self.inner.get_entry_mut(vaddr, false)?;
        if !entry.is_present() {
            entry.clear();
            return Err(PagingError::NotMapped);
        }
        let paddr = entry.paddr();
        let flags = entry.flags();
        entry.clear();
        self.push(vaddr);
        Ok((paddr, flags, size))
    }

    /// Maps a contiguous virtual memory region to a contiguous physical memory
    /// region with the given mapping `flags`.
    ///
    /// The virtual and physical memory regions start at `vaddr` and `paddr`
    /// respectively. The region size is `size`. The addresses and `size` must
    /// be aligned to 4K, otherwise it will return
    /// [`Err(PagingError::NotAligned)`].
    ///
    /// When `allow_huge` is true, it will try to map the region with huge pages
    /// if possible. Otherwise, it will map the region with 4K pages.
    ///
    /// [`Err(PagingError::NotAligned)`]: PagingError::NotAligned
    pub fn map_region(
        &mut self,
        vaddr: M::VirtAddr,
        get_paddr: impl Fn(M::VirtAddr) -> PhysAddr,
        size: usize,
        flags: MappingFlags,
        allow_huge: bool,
    ) -> PagingResult {
        let mut vaddr_usize: usize = vaddr.into();
        let mut size = size;
        if !PageSize::Size4K.is_aligned(vaddr_usize) || !PageSize::Size4K.is_aligned(size) {
            return Err(PagingError::NotAligned);
        }
        trace!(
            "map_region({:#x}): [{:#x}, {:#x}) {:?}",
            self.root_paddr(),
            vaddr_usize,
            vaddr_usize + size,
            flags,
        );
        while size > 0 {
            let vaddr = vaddr_usize.into();
            let paddr = get_paddr(vaddr);
            let page_size = if allow_huge {
                if PageSize::Size1G.is_aligned(vaddr_usize)
                    && paddr.is_aligned(PageSize::Size1G)
                    && size >= PageSize::Size1G as usize
                {
                    PageSize::Size1G
                } else if PageSize::Size2M.is_aligned(vaddr_usize)
                    && paddr.is_aligned(PageSize::Size2M)
                    && size >= PageSize::Size2M as usize
                {
                    PageSize::Size2M
                } else {
                    PageSize::Size4K
                }
            } else {
                PageSize::Size4K
            };
            self.map(vaddr, paddr, page_size, flags).inspect_err(|e| {
                error!("failed to map page: {vaddr_usize:#x?}({page_size:?}) -> {paddr:#x?}, {e:?}")
            })?;

            vaddr_usize += page_size as usize;
            size -= page_size as usize;
        }
        Ok(())
    }

    /// Unmaps a contiguous virtual memory region.
    ///
    /// The region must be mapped before using [`Self::map_region`], or
    /// unexpected behaviors may occur. It can deal with huge pages
    /// automatically.
    pub fn unmap_region(&mut self, vaddr: M::VirtAddr, size: usize) -> PagingResult {
        let mut vaddr_usize: usize = vaddr.into();
        let mut size = size;
        trace!(
            "unmap_region({:#x}) [{:#x}, {:#x})",
            self.root_paddr(),
            vaddr_usize,
            vaddr_usize + size,
        );
        while size > 0 {
            let vaddr = vaddr_usize.into();
            let (_, _, page_size) = self
                .unmap(vaddr)
                .inspect_err(|e| error!("failed to unmap page: {vaddr_usize:#x?}, {e:?}"))?;

            assert!(page_size.is_aligned(vaddr_usize));
            assert!(page_size as usize <= size);
            vaddr_usize += page_size as usize;
            size -= page_size as usize;
        }
        Ok(())
    }

    /// Updates mapping flags of a contiguous virtual memory region.
    ///
    /// The region must be mapped before using [`Self::map_region`], or
    /// unexpected behaviors may occur. It can deal with huge pages
    /// automatically.
    pub fn protect_region(
        &mut self,
        vaddr: M::VirtAddr,
        size: usize,
        flags: MappingFlags,
    ) -> PagingResult {
        let vaddr_usize: usize = vaddr.into();
        if !PageSize::Size4K.is_aligned(vaddr_usize) || !PageSize::Size4K.is_aligned(size) {
            return Err(PagingError::NotAligned);
        }
        let end_usize = vaddr_usize.checked_add(size).ok_or(PagingError::NotAligned)?;
        trace!(
            "protect_region({:#x}) [{:#x}, {:#x}) {:?}",
            self.root_paddr(),
            vaddr_usize,
            end_usize,
            flags,
        );
        let end: M::VirtAddr = end_usize.into();
        let mut next: M::VirtAddr = vaddr_usize.into();
        while let Some((first, run_end)) = self.inner.next_occupied_run(next, end) {
            let mut cur: usize = first.into();
            let run_end_usize: usize = run_end.into();
            while cur < run_end_usize {
                let page_vaddr: M::VirtAddr = cur.into();
                let (entry, page_size) = self.inner.get_entry_mut(page_vaddr, false)?;
                assert!(page_size.is_aligned(cur));
                assert!(cur + page_size as usize <= end_usize);
                if entry.is_present() {
                    entry.set_flags(flags, page_size.is_huge());
                    self.push(page_vaddr);
                }
                cur += page_size as usize;
            }
            next = cur.into();
        }
        Ok(())
    }

    /// Copy entries from another page table within the given virtual memory
    /// range.
    #[cfg(feature = "copy-from")]
    pub fn copy_from(&mut self, other: &PageTable64<M, PTE, H>, start: M::VirtAddr, size: usize) {
        if size == 0 {
            return;
        }
        other.lent_subtrees.store(true, core::sync::atomic::Ordering::Relaxed);
        let src_table = self.table_of(other.root_paddr);
        let root_paddr = self.root_paddr;
        let dst_table = self.inner.table_of_mut(root_paddr);
        let index_fn = if M::LEVELS == 3 {
            p3_index
        } else if M::LEVELS == 4 {
            p4_index
        } else {
            unreachable!()
        };
        let start_idx = index_fn(start.into());
        let end_idx = index_fn(start.into() + (size - 1)) + 1;
        assert!(start_idx < ENTRY_COUNT);
        assert!(end_idx <= ENTRY_COUNT);

        // Fork normally copies a sparse kernel half into a fresh user root.
        // Check the actual PTEs on both sides, so raw root updates and huge
        // leaves are visible without maintaining a second occupancy bitmap.
        // A previously borrowed root still needs every old loan reconciled.
        const GROUP: usize = 8;
        let no_borrows = self.inner.borrowed_entries.is_empty();
        for first in (start_idx..end_idx).step_by(GROUP) {
            let end = (first + GROUP).min(end_idx);
            let src = &src_table[first..end];
            let dst = &mut dst_table[first..end];
            if no_borrows && src.len() == GROUP {
                let bits = src.iter().zip(dst.iter()).fold(0, |bits, (from, to)| {
                    bits | from.bits() | to.bits()
                });
                if bits == 0 {
                    continue;
                }
            }
            self.inner.root_dirty |= dirty_groups(first, end - first);
            for (offset, (from, to)) in src.iter().zip(dst).enumerate() {
                // An empty source slot lends no table. A later allocation
                // under that slot belongs to this destination and must be freed.
                let borrowed = self.next_table(from).is_ok();
                let was_borrowed = self.inner.borrowed_entries.set(first + offset, borrowed);
                #[cfg(all(target_arch = "loongarch64", feature = "la-walk-cache"))]
                let to = &crate::local_asid::replace_root_entry(root_paddr, to, *from);
                if !was_borrowed && self.next_table(to).is_ok() {
                    // This subtree is being freed before drop. Its recorded
                    // frames must never be reclaimed again via the short list.
                    self.inner.owned_tables = None;
                    self.dealloc_tree(to.paddr(), 1);
                }
                #[cfg(not(all(target_arch = "loongarch64", feature = "la-walk-cache")))]
                {
                    *to = *from;
                }
            }
        }
        self.flusher.full = true;
    }

    /// Coalesce subsequent edits into one root-scoped fence at cursor drop.
    pub fn request_root_flush(&mut self) {
        self.flusher.full = true;
    }

    /// Flushes the TLB according to the recorded flush requests.
    pub fn flush(&mut self) {
        #[cfg(not(docsrs))]
        if self.flusher.full {
            M::flush_root(self.inner.root_paddr, None);
        } else if !self.flusher.addrs.is_empty() {
            M::flush_root_batch(self.inner.root_paddr, &self.flusher.addrs);
        }
        self.flusher.addrs.clear();
        self.flusher.full = false;
    }
}

impl<M: PagingMetaData, PTE: GenericPTE, H: PagingHandler> Drop
    for PageTable64Cursor<'_, M, PTE, H>
{
    fn drop(&mut self) {
        self.flush();
    }
}
