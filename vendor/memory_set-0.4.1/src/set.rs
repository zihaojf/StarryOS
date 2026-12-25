use alloc::collections::BTreeMap;
#[allow(unused_imports)] // this is a weird false alarm
use alloc::vec::Vec;
use core::{cell::Cell, fmt};

use memory_addr::{AddrRange, MemoryAddr};

use crate::{MappingBackend, MappingError, MappingResult, MemoryArea};

/// A container that maintains memory mappings ([`MemoryArea`]).
pub struct MemorySet<B: MappingBackend> {
    areas: BTreeMap<B::Addr, MemoryArea<B>>,
    // An interval proved empty by a gap walk or a successful unmap.
    // Protect/split never adds coverage. Every operation that may add
    // coverage consumes this hint before modifying the tree.
    gap: Cell<Option<(B::Addr, B::Addr)>>,
    last_find: Cell<Option<(B::Addr, B::Addr, usize)>>,
    // (start, end, next_area_start, &mut MemoryArea) for O(1) sequential brk growth.
    extend_hint: Cell<Option<(B::Addr, B::Addr, Option<B::Addr>, usize)>>,
}

impl<B: MappingBackend> MemorySet<B> {
    /// Creates a new memory set.
    pub const fn new() -> Self {
        Self {
            areas: BTreeMap::new(),
            last_find: Cell::new(None),
            gap: Cell::new(None),
            extend_hint: Cell::new(None),
        }
    }

    /// Returns the number of memory areas in the memory set.
    pub fn len(&self) -> usize {
        self.areas.len()
    }

    /// Returns `true` if the memory set contains no memory areas.
    pub fn is_empty(&self) -> bool {
        self.areas.is_empty()
    }

    /// Returns the iterator over all memory areas.
    pub fn iter(&self) -> impl Iterator<Item = &MemoryArea<B>> {
        self.areas.values()
    }

    /// Returns an iterator over memory areas whose start address is `>= start`.
    pub fn iter_from(&self, start: B::Addr) -> impl Iterator<Item = &MemoryArea<B>> {
        self.areas.range(start..).map(|(_, a)| a)
    }

    /// Returns whether the given address range overlaps with any existing area.
    pub fn overlaps(&self, range: AddrRange<B::Addr>) -> bool {
        // Areas are disjoint and ordered. Only the last one starting
        // before the requested end can reach into the requested interval.
        !range.is_empty() && self.areas.range(..range.end).next_back()
            .is_some_and(|(_, area)| area.end() > range.start)
    }

    /// Finds the memory area that contains the given address.
    pub fn find(&self, addr: B::Addr) -> Option<&MemoryArea<B>> {
        if let Some((start, end, ptr)) = self.last_find.get() {
            if addr >= start && addr < end {
                return Some(unsafe { &*(ptr as *const MemoryArea<B>) });
            }
        }
        let candidate = self.areas.range(..=addr).next_back().map(|(_, a)| a);
        let found = candidate.filter(|a| a.va_range().contains(addr))?;
        self.last_find
            .set(Some((found.start(), found.end(), found as *const _ as usize)));
        Some(found)
    }

    /// Finds a free area that can accommodate the given size.
    ///
    /// The search starts from the given `hint` address, and the area should be
    /// within the given `limit` range.
    ///
    /// # Notes
    /// The `align` parameter specifies the alignment of the start address and
    /// the size of the area. The start address of the resulting area will
    /// be aligned to this value. Also, the size of the area must be a multiple
    /// of this value.
    ///
    /// # Returns
    /// Returns the start address of the free area. Returns `None` if no such
    /// area is found.
    pub fn find_free_area(
        &self,
        hint: B::Addr,
        size: usize,
        limit: AddrRange<B::Addr>,
        align: usize,
    ) -> Option<B::Addr> {
        if !align.is_power_of_two() || size % align != 0 {
            return None;
        }
        let round_up = |addr: B::Addr| addr.checked_add(align - 1).map(|a| a.align_down(align));
        let scan_start = round_up(hint.max(limit.start))?;
        if let Some((lo, hi)) = self.gap.get() {
            if scan_start >= lo && scan_start.checked_add(size)
                .is_some_and(|end| end <= hi && end <= limit.end)
            {
                return Some(scan_start);
            }
        }
        let mut gap_end = limit.end;
        let mut candidate = scan_start;
        if let Some((_, area)) = self.areas.range(..scan_start).next_back() {
            candidate = round_up(area.end())?.max(scan_start);
        }
        // Rounding the predecessor's end can cross the start of the next
        // mapping and land inside it. Keep the iterator at the original
        // search boundary while advancing the aligned candidate.
        for (&addr, area) in self.areas.range(scan_start..) {
            if candidate.checked_add(size).is_some_and(|end| end <= addr) {
                gap_end = gap_end.min(addr);
                break;
            }
            candidate = round_up(area.end())?;
        }
        if candidate.checked_add(size)? > gap_end { return None; }
        self.gap.set(Some((candidate, gap_end)));
        Some(candidate)
    }

    /// Add a new memory mapping.
    ///
    /// The mapping is represented by a [`MemoryArea`].
    ///
    /// If the new area overlaps with any existing area, the behavior is
    /// determined by the `unmap_overlap` parameter. If it is `true`, the
    /// overlapped regions will be unmapped first. Otherwise, it returns an
    /// error.
    pub fn map(
        &mut self,
        area: MemoryArea<B>,
        page_table: &mut B::PageTable,
        unmap_overlap: bool,
    ) -> MappingResult {
        self.last_find.set(None);
        self.extend_hint.set(None);
        if area.va_range().is_empty() {
            return Err(MappingError::InvalidParam);
        }

        let gap = self.gap.take();
        let vacant = gap.is_some_and(|(lo, hi)| lo <= area.start() && area.end() <= hi);
        if !vacant && self.overlaps(area.va_range()) {
            if unmap_overlap {
                self.unmap(area.start(), area.size(), page_table)?;
                self.gap.set(None);
            } else {
                return Err(MappingError::AlreadyExists);
            }
        }

        area.map_area(page_table)?;
        if let Some((_, hi)) = gap.filter(|&(_, hi)| vacant && area.end() < hi) {
            self.gap.set(Some((area.end(), hi)));
        }
        assert!(self.areas.insert(area.start(), area).is_none());
        Ok(())
    }

    /// Append a mapping already installed by its backend, in ascending
    /// virtual address order. Used when cloning a populated address space:
    /// the backend must have installed any required PTEs before this call.
    pub fn append_mapped(&mut self, area: MemoryArea<B>) -> MappingResult {
        self.gap.set(None);
        self.last_find.set(None);
        self.extend_hint.set(None);
        if area.va_range().is_empty() {
            return Err(MappingError::InvalidParam);
        }
        if self.areas.last_key_value().is_some_and(|(_, last)| last.end() > area.start()) {
            return Err(MappingError::AlreadyExists);
        }
        self.areas.insert(area.start(), area);
        Ok(())
    }

    /// Extends the immediately preceding area in-place if it ends at `start`,
    /// satisfies `can_extend(prev)`, and `[start, start + size)` does not overlap
    /// any following area. Returns `Ok(true)` if extended, `Ok(false)` if not
    /// extendable (caller can fall back to [`Self::map`]).
    pub fn try_extend_prev(
        &mut self,
        start: B::Addr,
        size: usize,
        can_extend: impl FnOnce(&MemoryArea<B>) -> bool,
    ) -> MappingResult<bool> {
        self.gap.set(None);
        self.last_find.set(None);
        let end = start.checked_add(size).ok_or(MappingError::InvalidParam)?;
        if size == 0 {
            return Err(MappingError::InvalidParam);
        }
        if let Some((key, prev_end, next_start, ptr)) = self.extend_hint.get() {
            if prev_end == start && next_start.is_none_or(|n| end <= n) {
                // SAFETY: no mutation occurred since `extend_hint` was recorded.
                let prev = unsafe { &mut *(ptr as *mut MemoryArea<B>) };
                if can_extend(prev) {
                    prev.set_end(end);
                    self.extend_hint.set(Some((key, end, next_start, ptr)));
                    self.last_find.set(Some((key, end, ptr)));
                    return Ok(true);
                }
                self.extend_hint.set(None);
                return Ok(false);
            }
        }
        self.extend_hint.set(None);
        // The last key below end is either in the new interval or its
        // only possible predecessor. A key at end is disjoint.
        let (key, prev_ptr) = if let Some((&key, prev)) = self.areas.range_mut(..end).next_back() {
            if key >= start {
                return Err(MappingError::AlreadyExists);
            }
            if prev.end() == start && can_extend(prev) {
                prev.set_end(end);
                (key, prev as *const _ as usize)
            } else {
                return Ok(false);
            }
        } else {
            return Ok(false);
        };
        let next_start = self.areas.range(end..).next().map(|(&k, _)| k);
        self.extend_hint.set(Some((key, end, next_start, prev_ptr)));
        self.last_find.set(Some((key, end, prev_ptr)));
        Ok(true)
    }

    /// Remove memory mappings within the given address range.
    ///
    /// All memory areas that are fully contained in the range will be removed
    /// directly. If the area intersects with the boundary, it will be shrinked.
    /// If the unmapped range is in the middle of an existing area, it will be
    /// split into two areas.
    pub fn unmap(
        &mut self,
        start: B::Addr,
        size: usize,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        self.last_find.set(None);
        self.extend_hint.set(None);
        let range =
            AddrRange::try_from_start_size(start, size).ok_or(MappingError::InvalidParam)?;
        if range.is_empty() {
            return Ok(());
        }

        let end = range.end;

        // A stack and its protection guard are commonly adjacent VMAs.
        // Use the occupied entry for both lookup and removal until a gap
        // or a partial area requires the general splitting path.
        let mut cursor = start;
        while let alloc::collections::btree_map::Entry::Occupied(entry) = self.areas.entry(cursor) {
            let next = entry.get().end();
            if next > end {
                break;
            }
            entry.get().unmap_area(page_table)?;
            entry.remove();
            if next == end {
                self.gap.set(Some((start, end)));
                return Ok(());
            }
            cursor = next;
        }

        while let Some((&area_start, area)) = self.areas.range(cursor..end).next() {
            let area_end = area.end();
            if area_end <= end {
                area.unmap_area(page_table)?;
                self.areas.remove(&area_start);
                cursor = area_end;
            } else {
                break;
            }
        }

        // Shrink right if the area intersects with the left boundary.
        if let Some((&before_start, before)) = self.areas.range_mut(..start).next_back() {
            let before_end = before.end();
            if before_end > start {
                if before_end <= end {
                    // the unmapped area is at the end of `before`.
                    before.shrink_right(start.sub_addr(before_start), page_table)?;
                } else {
                    // the unmapped area is in the middle `before`, need to split.
                    let right_part = before.split(end).unwrap();
                    before.shrink_right(start.sub_addr(before_start), page_table)?;
                    assert_eq!(right_part.start().into(), Into::<usize>::into(end));
                    self.areas.insert(end, right_part);
                }
            }
        }

        // Shrink left if the area intersects with the right boundary.
        if let Some((&after_start, after)) = self.areas.range_mut(start..).next() {
            let after_end = after.end();
            if after_start < end {
                // the unmapped area is at the start of `after`.
                let mut new_area = self.areas.remove(&after_start).unwrap();
                new_area.shrink_left(after_end.sub_addr(end), page_table)?;
                assert_eq!(new_area.start().into(), Into::<usize>::into(end));
                self.areas.insert(end, new_area);
            }
        }

        self.gap.set(Some((start, end)));
        Ok(())
    }

    /// Remove all memory areas and the underlying mappings.
    pub fn clear(&mut self, page_table: &mut B::PageTable) -> MappingResult {
        self.gap.set(None);
        self.last_find.set(None);
        self.extend_hint.set(None);
        for (_, area) in self.areas.iter() {
            area.unmap_area(page_table)?;
        }
        self.areas.clear();
        Ok(())
    }

    fn protect_area_entry<const TOUCH_PT: bool>(
        area_start: B::Addr,
        area: &mut MemoryArea<B>,
        start: B::Addr,
        end: B::Addr,
        size: usize,
        update_flags: &impl Fn(B::Flags) -> Option<B::Flags>,
        page_table: Option<&mut B::PageTable>,
        on_insert: &mut impl FnMut(B::Addr, MemoryArea<B>),
    ) -> MappingResult {
        let area_end = area.end();
        if area_end <= start || area_start >= end {
            return Ok(());
        }
        let Some(new_flags) = update_flags(area.flags()) else {
            return Ok(());
        };
        if area_start >= start && area_end <= end {
            // [   prot   ]
            //   [ area ]
            if TOUCH_PT {
                area.protect_area(new_flags, page_table.unwrap())?;
            }
            area.set_flags(new_flags);
        } else if area_start < start && area_end > end {
            //        [ prot ]
            // [ left | area | right ]
            let right_part = area.split(end).unwrap();
            area.set_end(start);

            let mut middle_part =
                MemoryArea::new(start, size, area.flags(), area.backend().clone());
            if TOUCH_PT {
                middle_part.protect_area(new_flags, page_table.unwrap())?;
            }
            middle_part.set_flags(new_flags);

            on_insert(right_part.start(), right_part);
            on_insert(middle_part.start(), middle_part);
        } else if area_end > end {
            // [    prot ]
            //   [  area | right ]
            let right_part = area.split(end).unwrap();
            if TOUCH_PT {
                area.protect_area(new_flags, page_table.unwrap())?;
            }
            area.set_flags(new_flags);

            on_insert(right_part.start(), right_part);
        } else {
            //        [ prot    ]
            // [ left |  area ]
            let mut right_part = area.split(start).unwrap();
            if TOUCH_PT {
                right_part.protect_area(new_flags, page_table.unwrap())?;
            }
            right_part.set_flags(new_flags);

            on_insert(right_part.start(), right_part);
        }
        Ok(())
    }

    fn protect_inner<const TOUCH_PT: bool>(
        &mut self,
        start: B::Addr,
        size: usize,
        update_flags: impl Fn(B::Flags) -> Option<B::Flags>,
        mut page_table: Option<&mut B::PageTable>,
    ) -> MappingResult {
        self.last_find.set(None);
        self.extend_hint.set(None);
        let end = start.checked_add(size).ok_or(MappingError::InvalidParam)?;
        if size == 0 {
            return Ok(());
        }
        // Single-VMA fast path: stack-allocate at most two split segments
        // to avoid a heap Vec allocation on every mprotect split.
        let mut first_ins: [Option<(B::Addr, MemoryArea<B>)>; 2] = [None, None];
        let mut first_len = 0usize;
        let mut covered = false;
        if let Some((&area_start, area)) = self.areas.range_mut(..=start).next_back() {
            if area.end() > start {
                covered = area.end() >= end;
                Self::protect_area_entry::<TOUCH_PT>(
                    area_start,
                    area,
                    start,
                    end,
                    size,
                    &update_flags,
                    page_table.as_deref_mut(),
                    &mut |k, v| {
                        first_ins[first_len] = Some((k, v));
                        first_len += 1;
                    },
                )?;
            }
        }
        if covered {
            for slot in &mut first_ins[..first_len] {
                if let Some((k, v)) = slot.take() {
                    self.areas.insert(k, v);
                }
            }
            return Ok(());
        }
        let mut to_insert = Vec::new();
        for slot in &mut first_ins[..first_len] {
            if let Some(pair) = slot.take() {
                to_insert.push(pair);
            }
        }
        {
            use core::ops::Bound::Excluded;
            for (&area_start, area) in self.areas.range_mut((Excluded(start), Excluded(end))) {
                Self::protect_area_entry::<TOUCH_PT>(
                    area_start,
                    area,
                    start,
                    end,
                    size,
                    &update_flags,
                    page_table.as_deref_mut(),
                    &mut |k, v| to_insert.push((k, v)),
                )?;
            }
        }
        if !to_insert.is_empty() {
            self.areas.extend(to_insert);
        }
        Ok(())
    }

    /// Change the flags of memory mappings within the given address range.
    ///
    /// `update_flags` is a function that receives old flags and processes
    /// new flags (e.g., some flags can not be changed through this interface).
    /// It returns [`None`] if there is no bit to change.
    ///
    /// Memory areas will be skipped according to `update_flags`. Memory areas
    /// that are fully contained in the range or contains the range or
    /// intersects with the boundary will be handled similarly to `munmap`.
    pub fn protect(
        &mut self,
        start: B::Addr,
        size: usize,
        update_flags: impl Fn(B::Flags) -> Option<B::Flags>,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        self.protect_inner::<true>(start, size, update_flags, Some(page_table))
    }

    /// Update VMA flags only, for ranges proven to contain no page-table entries.
    pub fn protect_meta_only(
        &mut self,
        start: B::Addr,
        size: usize,
        update_flags: impl Fn(B::Flags) -> Option<B::Flags>,
    ) -> MappingResult {
        self.protect_inner::<false>(start, size, update_flags, None)
    }
}

impl<B: MappingBackend> Default for MemorySet<B> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B: MappingBackend> fmt::Debug for MemorySet<B>
where
    B::Addr: fmt::Debug,
    B::Flags: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.areas.values()).finish()
    }
}
