use alloc::vec::Vec;

use axerrno::{AxError, AxResult};

use super::FileDescriptor;
use crate::task::AX_FILE_LIMIT;

const WORDS: usize = AX_FILE_LIMIT / 64;

#[derive(Clone, Copy, Default)]
pub struct FdBits([u64; WORDS]);

impl FdBits {
    #[inline(always)]
    pub fn set(&mut self, bit: usize, value: bool) {
        let idx = bit >> 6;
        let mask = 1u64 << (bit & 63);
        if value {
            self.0[idx] |= mask;
        } else {
            self.0[idx] &= !mask;
        }
    }

    // Preserve native alignment when querying the first one or two
    // descriptor words. The byte slice remains available for arbitrary sets.
    #[inline(always)]
    pub(crate) fn first_word(&self) -> u64 {
        self.0[0]
    }

    #[inline(always)]
    pub(crate) fn first_pair(&self) -> u128 {
        #[cfg(target_endian = "little")]
        let (lo, hi) = (self.0[0], self.0[1]);
        #[cfg(target_endian = "big")]
        let (lo, hi) = (self.0[1], self.0[0]);
        u128::from(lo) | (u128::from(hi) << 64)
    }

    #[inline(always)]
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `[u64; WORDS]` has no padding and is valid for any byte read.
        unsafe { core::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), WORDS * 8) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }

    #[inline]
    pub fn next_false_index(&self, start: usize) -> Option<usize> {
        if start >= AX_FILE_LIMIT {
            return None;
        }
        let mut word_idx = start >> 6;
        let bit_off = start & 63;
        let first_free = (!self.0[word_idx]) & (!0u64 << bit_off);
        if first_free != 0 {
            return Some((word_idx << 6) + first_free.trailing_zeros() as usize);
        }
        word_idx += 1;
        while word_idx < WORDS {
            let free = !self.0[word_idx];
            if free != 0 {
                return Some((word_idx << 6) + free.trailing_zeros() as usize);
            }
            word_idx += 1;
        }
        None
    }
}

pub struct FdBitsIter<'a> {
    bits: &'a FdBits,
    front_word: usize,
    front_cur: u64,
    back_word: usize,
    back_cur: u64,
}

impl<'a> FdBitsIter<'a> {
    fn new(bits: &'a FdBits) -> Self {
        Self {
            bits,
            front_word: 0,
            front_cur: bits.0[0],
            back_word: WORDS - 1,
            back_cur: bits.0[WORDS - 1],
        }
    }
}

impl Iterator for FdBitsIter<'_> {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        while self.front_cur == 0 {
            if self.front_word >= self.back_word {
                return None;
            }
            self.front_word += 1;
            self.front_cur = if self.front_word == self.back_word {
                let w = self.back_cur;
                self.back_cur = 0;
                w
            } else {
                self.bits.0[self.front_word]
            };
        }
        let tz = self.front_cur.trailing_zeros() as usize;
        self.front_cur &= self.front_cur - 1;
        Some((self.front_word << 6) + tz)
    }
}

impl DoubleEndedIterator for FdBitsIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<usize> {
        while self.back_cur == 0 {
            if self.back_word <= self.front_word {
                if self.front_cur != 0 {
                    let lz = self.front_cur.leading_zeros() as usize;
                    let bit = 63 - lz;
                    self.front_cur &= !(1u64 << bit);
                    return Some((self.front_word << 6) + bit);
                }
                return None;
            }
            self.back_word -= 1;
            self.back_cur = if self.back_word == self.front_word {
                let w = self.front_cur;
                self.front_cur = 0;
                w
            } else {
                self.bits.0[self.back_word]
            };
        }
        let lz = self.back_cur.leading_zeros() as usize;
        let bit = 63 - lz;
        self.back_cur &= !(1u64 << bit);
        Some((self.back_word << 6) + bit)
    }
}

#[derive(Clone, Default)]
pub struct FileTable {
    slots: Vec<Option<FileDescriptor>>,
    // All fds below this bound are occupied. Defer searching above it until
    // another allocation: a close may make the same slot available again.
    next_fd: usize,
    cloexec_count: usize,
    occupied: FdBits,
    always_ready: FdBits,
    generation: u64,
}

impl FileTable {
    #[inline(always)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline(always)]
    pub fn get(&self, fd: usize) -> Option<&FileDescriptor> {
        self.slots.get(fd)?.as_ref()
    }

    pub fn set_cloexec(&mut self, fd: usize, enabled: bool) -> AxResult<()> {
        let entry = self
            .slots
            .get_mut(fd)
            .and_then(Option::as_mut)
            .ok_or(AxError::BadFileDescriptor)?;
        if entry.cloexec != enabled {
            entry.cloexec = enabled;
            if enabled {
                self.cloexec_count += 1;
            } else {
                self.cloexec_count -= 1;
            }
        }
        Ok(())
    }

    /// The exiting task has detached its handle. With exclusive ownership,
    /// move only the slot vector, leaving both bitmaps in the allocation.
    /// Release that allocation before any descriptor can wake a waiter.
    pub(crate) fn close_on_exit(mut files: super::SharedFileTable) {
        use alloc::sync::Arc;

        #[cold]
        #[inline(never)]
        fn take_last(files: super::SharedFileTable) -> Option<Vec<Option<FileDescriptor>>> {
            // A weak observer blocks get_mut and might have upgraded since
            // the strong-count hint. Preserve the last-owner check.
            let mut table = Arc::into_inner(files)?;
            Some(core::mem::take(&mut table.get_mut().slots))
        }

        let slots = if let Some(table) = Arc::get_mut(&mut files) {
            let slots = core::mem::take(&mut table.get_mut().slots);
            drop(files);
            slots
        } else if let Some(slots) = take_last(files) {
            slots
        } else {
            return;
        };
        // No table or generation remains visible. Close in ascending fd
        // order and retain the preemption point after every live entry.
        for file in slots.into_iter().flatten() {
            drop(file);
            axtask::future::poll_rt_preempt();
        }
    }

    pub fn close_cloexec(&mut self) {
        if self.cloexec_count == 0 {
            return;
        }
        let occupied = self.occupied;
        for fd in FdBitsIter::new(&occupied) {
            if self.get(fd).is_some_and(|e| e.cloexec) {
                self.remove(fd);
                if self.cloexec_count == 0 {
                    break;
                }
            }
        }
    }

    pub(crate) fn close_range(&mut self, first: usize, last: usize, cloexec: bool) {
        if first >= self.slots.len() {
            return;
        }
        // Snapshot the bitmap because each removal clears a bit.
        let occupied = self.occupied;
        let mut ids = FdBitsIter::new(&occupied);
        ids.front_word = first >> 6;
        ids.front_cur = occupied.0[ids.front_word] & (!0u64 << (first & 63));
        for fd in ids.take_while(|&fd| fd <= last) {
            if cloexec {
                let _ = self.set_cloexec(fd, true);
            } else {
                self.remove(fd);
            }
        }
    }

    pub fn ids(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        FdBitsIter::new(&self.occupied)
    }

    pub fn count(&self) -> usize {
        self.occupied.len()
    }

    #[inline(always)]
    pub fn always_ready(&self) -> &FdBits {
        &self.always_ready
    }

    pub fn add(&mut self, entry: FileDescriptor) -> AxResult<usize> {
        self.add_in_range(entry, 0, AX_FILE_LIMIT)
    }

    pub fn add_in_range(
        &mut self,
        entry: FileDescriptor,
        min: usize,
        limit: usize,
    ) -> AxResult<usize> {
        self.add_with(min, limit, || entry)
    }

    // A recently closed descriptor can be replaced without growing the
    // vector or scanning the bitmap. Leave an occupied slot to add_with.
    #[inline]
    pub(super) fn try_install_next(
        &mut self, limit: usize, entry: &mut Option<FileDescriptor>,
    ) -> Option<usize> {
        self.try_install_next_with(limit, || entry.take())
    }

    #[inline]
    pub(crate) fn peek_next_free(&self, limit: usize) -> Option<usize> {
        let fd = self.next_fd;
        if fd >= limit.min(AX_FILE_LIMIT) || self.slots.get(fd)?.is_some() {
            return None;
        }
        Some(fd)
    }

    /// Validate the exact vacant slot before committing a namespace edit.
    /// Once the callback returns a descriptor, installation cannot fail.
    #[inline]
    pub(crate) fn try_install_next_with(
        &mut self, limit: usize, make: impl FnOnce() -> Option<FileDescriptor>,
    ) -> Option<usize> {
        let fd = self.next_fd;
        if fd >= limit.min(AX_FILE_LIMIT) || self.slots.get(fd)?.is_some() {
            return None;
        }
        let file = make()?;
        if file.cloexec { self.cloexec_count += 1; }
        self.always_ready.set(fd, file.inner.always_ready());
        self.occupied.set(fd, true);
        self.slots[fd] = Some(file);
        self.next_fd = fd + 1;
        self.generation = self.generation.wrapping_add(1);
        Some(fd)
    }

    // Search and install under the same writer. Never consume the caller's
    // descriptor on EMFILE so it can be dropped outside the table lock.
    pub(super) fn add_with(
        &mut self,
        min: usize,
        limit: usize,
        entry: impl FnOnce() -> FileDescriptor,
    ) -> AxResult<usize> {
        let start = min.max(self.next_fd);
        let limit = limit.min(AX_FILE_LIMIT);
        if start >= limit {
            return Err(AxError::TooManyOpenFiles);
        }
        let fd = if self.slots.get(start).is_some_and(Option::is_some) {
            self.occupied
                .next_false_index(start)
                .filter(|&fd| fd < limit)
                .ok_or(AxError::TooManyOpenFiles)?
        } else {
            start
        };
        self.install(start, fd, entry());
        Ok(fd)
    }

    pub fn add_at(&mut self, fd: usize, entry: FileDescriptor) -> AxResult<usize> {
        if fd >= AX_FILE_LIMIT || self.slots.get(fd).is_some_and(Option::is_some) {
            return Err(AxError::BadFileDescriptor);
        }
        self.install(fd, fd, entry);
        Ok(fd)
    }

    // [start, fd) was occupied. Advance past it only if we searched from
    // the lower bound. F_DUPFD and dup3 can leave lower slots free.
    #[inline]
    fn install(&mut self, start: usize, fd: usize, entry: FileDescriptor) {
        debug_assert!(fd < AX_FILE_LIMIT && self.get(fd).is_none());
        let ready = entry.inner.always_ready();
        if entry.cloexec {
            self.cloexec_count += 1;
        }
        if fd < self.slots.len() {
            self.slots[fd] = Some(entry);
        } else {
            if fd > self.slots.len() {
                self.slots.resize_with(fd, || None);
            }
            self.slots.push(Some(entry));
        }
        self.always_ready.set(fd, ready);
        self.occupied.set(fd, true);
        self.generation = self.generation.wrapping_add(1);
        if start == self.next_fd {
            self.next_fd = fd + 1;
        }
    }

    #[inline]
    pub fn remove(&mut self, fd: usize) -> Option<FileDescriptor> {
        let old = self.slots.get_mut(fd)?.take()?;
        if old.cloexec {
            self.cloexec_count -= 1;
        }
        self.next_fd = self.next_fd.min(fd);
        self.occupied.set(fd, false);
        self.always_ready.set(fd, false);
        self.generation = self.generation.wrapping_add(1);
        // Keep small holes addressable for the next allocation. A sparse
        // high fd must still shrink the table before a fork clones it.
        if fd >= 16 && fd + 1 == self.slots.len() {
            while self.slots.len() > 16 && self.slots.last().is_some_and(Option::is_none) {
                self.slots.pop();
            }
        }
        Some(old)
    }
}
