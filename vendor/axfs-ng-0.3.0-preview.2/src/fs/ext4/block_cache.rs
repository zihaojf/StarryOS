use alloc::vec::Vec;
use lwext4_rust::{EXT4_DEV_BSIZE, Ext4Result};

const PAGE_BYTES: usize = 4096;
const SECTORS_PER_PAGE: u64 = (PAGE_BYTES / EXT4_DEV_BSIZE) as u64;
const CACHE_PAGES: usize = 2048;
// Bound the size of each device request and the scratch space held per mount.
const WRITEBACK_PAGES: usize = 16;

#[derive(Clone, Copy, Default)]
struct Slot {
    tag: Option<u64>,
    dirty: bool,
}

/// Write-back cache of device blocks, shared by all open files on the mount.
/// Pages are stored in a single contiguous backing buffer so multi-page runs
/// flush directly without an intermediate copy.
pub(super) struct BlockCache {
    slots: Vec<Slot>,
    dirty_count: usize,
    data: Vec<u8>,
}

impl BlockCache {
    pub fn new() -> Self {
        let mut slots = Vec::new();
        if slots.try_reserve_exact(CACHE_PAGES).is_ok() {
            slots.resize(CACHE_PAGES, Slot::default());
        }
        Self {
            slots,
            dirty_count: 0,
            data: Vec::new(),
        }
    }

    #[inline]
    fn ensure_data(&mut self) -> bool {
        if !self.data.is_empty() {
            return true;
        }
        let total = CACHE_PAGES * PAGE_BYTES;
        if self.data.try_reserve_exact(total).is_err() {
            return false;
        }
        self.data.resize(total, 0);
        true
    }

    #[inline]
    fn slot_bytes(&self, i: usize) -> &[u8] {
        let base = i * PAGE_BYTES;
        &self.data[base..base + PAGE_BYTES]
    }

    #[inline]
    fn slot_bytes_mut(&mut self, i: usize) -> &mut [u8] {
        let base = i * PAGE_BYTES;
        &mut self.data[base..base + PAGE_BYTES]
    }

    fn chunks(sector: u64, len: usize) -> impl Iterator<Item = (u64, usize, usize)> {
        let mut page = sector / SECTORS_PER_PAGE;
        let mut offset = (sector % SECTORS_PER_PAGE) as usize * EXT4_DEV_BSIZE;
        let mut left = len;
        core::iter::from_fn(move || {
            if left == 0 {
                return None;
            }
            let n = left.min(PAGE_BYTES - offset);
            let chunk = (page, offset, n);
            left -= n;
            page += 1;
            offset = 0;
            Some(chunk)
        })
    }

    pub fn read(&self, sector: u64, mut dst: &mut [u8]) -> bool {
        if self.slots.is_empty() || self.data.is_empty() {
            return false;
        }
        for (page, offset, n) in Self::chunks(sector, dst.len()) {
            let i = page as usize % CACHE_PAGES;
            let slot = &self.slots[i];
            if slot.tag != Some(page) {
                return false;
            }
            let (out, tail) = dst.split_at_mut(n);
            out.copy_from_slice(&self.slot_bytes(i)[offset..offset + n]);
            dst = tail;
        }
        true
    }

    /// Test against cached bytes. A partial or missing match must submit the
    /// write.
    pub fn matches(&self, sector: u64, mut src: &[u8]) -> bool {
        if self.slots.is_empty() || self.data.is_empty() || src.is_empty() {
            return false;
        }
        for (page, offset, n) in Self::chunks(sector, src.len()) {
            let i = page as usize % CACHE_PAGES;
            let slot = &self.slots[i];
            if slot.tag != Some(page) || !crate::equal_bytes(&self.slot_bytes(i)[offset..offset + n], &src[..n]) {
                return false;
            }
            src = &src[n..];
        }
        true
    }

    // A miss in the middle of a multi-page read must not replace newer
    // dirty data with a stale device image. Only touch the overlapping slots.
    pub fn prepare_read<F>(&mut self, sector: u64, len: usize, mut write: F) -> Ext4Result<()>
    where
        F: FnMut(u64, &[u8]) -> Ext4Result<()>,
    {
        if self.dirty_count == 0 || len <= EXT4_DEV_BSIZE {
            return Ok(());
        }
        for (page, _, _) in Self::chunks(sector, len) {
            let i = page as usize % CACHE_PAGES;
            if self.slots[i].dirty && self.slots[i].tag == Some(page) {
                self.flush_run(i, &mut write)?;
            }
        }
        Ok(())
    }

    // Slots are direct-mapped. Consecutive indices need not have consecutive
    // tags, so stop at a hole, a clean page, a wrap or a disjoint disk range.
    // Nothing becomes clean until the whole request has succeeded.
    fn flush_run<F>(&mut self, i: usize, write: &mut F) -> Ext4Result<()>
    where
        F: FnMut(u64, &[u8]) -> Ext4Result<()>,
    {
        let start = self.slots[i].tag.expect("dirty block without tag");
        let end = self.slots.len().min(i + WRITEBACK_PAGES);
        let mut count = 1;
        while i + count < end {
            let next = &self.slots[i + count];
            if !next.dirty || next.tag != Some(start + count as u64) {
                break;
            }
            count += 1;
        }
        let sector = start * SECTORS_PER_PAGE;
        let byte_start = i * PAGE_BYTES;
        let byte_end = (i + count) * PAGE_BYTES;
        write(sector, &self.data[byte_start..byte_end])?;
        for slot in &mut self.slots[i..i + count] {
            slot.dirty = false;
        }
        self.dirty_count -= count;
        Ok(())
    }

    /// Absorb a write into the write-back cache if every covered chunk either
    /// hits an existing resident page or replaces a full 4 KiB page.
    /// Returns `Ok(true)` if the entire write was buffered, or `Ok(false)` if
    /// the caller should write directly to the underlying device.
    pub fn write_back<F>(
        &mut self,
        sector: u64,
        mut src: &[u8],
        mut flush_page: F,
    ) -> Ext4Result<bool>
    where
        F: FnMut(u64, &[u8]) -> Ext4Result<()>,
    {
        if self.slots.is_empty() || src.is_empty() {
            return Ok(false);
        }
        if !self.ensure_data() {
            return Ok(false);
        }
        // Check atomically whether all chunks can be absorbed without a read-modify-write.
        for (page, _, n) in Self::chunks(sector, src.len()) {
            let slot = &self.slots[page as usize % CACHE_PAGES];
            if slot.tag != Some(page) && n != PAGE_BYTES {
                return Ok(false);
            }
        }
        for (page, offset, n) in Self::chunks(sector, src.len()) {
            let i = page as usize % CACHE_PAGES;
            if self.slots[i].dirty && self.slots[i].tag != Some(page) {
                self.flush_run(i, &mut flush_page)?;
            }
            let (input, tail) = src.split_at(n);
            src = tail;
            if self.slots[i].tag != Some(page) {
                self.slots[i].tag = Some(page);
            }
            self.slot_bytes_mut(i)[offset..offset + n].copy_from_slice(input);
            if !self.slots[i].dirty {
                self.slots[i].dirty = true;
                self.dirty_count += 1;
            }
        }
        Ok(true)
    }

    /// Called after a device read or direct write succeeded. Evicts and flushes
    /// any colliding dirty slot before overwriting it.
    pub fn remember<F>(
        &mut self,
        sector: u64,
        mut src: &[u8],
        mut flush_page: F,
    ) -> Ext4Result<()>
    where
        F: FnMut(u64, &[u8]) -> Ext4Result<()>,
    {
        if self.slots.is_empty() || !self.ensure_data() {
            return Ok(());
        }
        for (page, offset, n) in Self::chunks(sector, src.len()) {
            let i = page as usize % CACHE_PAGES;
            if n == PAGE_BYTES && self.slots[i].dirty && self.slots[i].tag != Some(page) {
                self.flush_run(i, &mut flush_page)?;
            }
            let (input, tail) = src.split_at(n);
            src = tail;
            if self.slots[i].tag != Some(page) {
                if n != PAGE_BYTES {
                    continue;
                }
                self.slots[i].tag = Some(page);
            } else if n == PAGE_BYTES && self.slots[i].dirty {
                // Full page was just written directly to device, so it is clean.
                self.slots[i].dirty = false;
                self.dirty_count -= 1;
            }
            self.slot_bytes_mut(i)[offset..offset + n].copy_from_slice(input);
        }
        Ok(())
    }

    /// Flush all dirty slots to the underlying device.
    pub fn flush_all<F>(&mut self, mut flush_page: F) -> Ext4Result<()>
    where
        F: FnMut(u64, &[u8]) -> Ext4Result<()>,
    {
        if self.dirty_count == 0 || self.slots.is_empty() {
            return Ok(());
        }
        for i in 0..self.slots.len() {
            if self.slots[i].dirty {
                self.flush_run(i, &mut flush_page)?;
                if self.dirty_count == 0 {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Invalidate cached pages in `[sector, sector + len/512)`.
    /// If `flush_partial` is true, any dirty page that is only partially
    /// covered is flushed before invalidation so untouched sectors are not lost.
    pub fn invalidate_with<F>(
        &mut self,
        sector: u64,
        len: usize,
        mut flush_page: F,
    ) -> Ext4Result<()>
    where
        F: FnMut(u64, &[u8]) -> Ext4Result<()>,
    {
        if self.slots.is_empty() {
            return Ok(());
        }
        for (page, _, n) in Self::chunks(sector, len) {
            let i = page as usize % CACHE_PAGES;
            if self.slots[i].tag == Some(page) {
                if self.slots[i].dirty {
                    if n != PAGE_BYTES {
                        let base = i * PAGE_BYTES;
                        flush_page(page * SECTORS_PER_PAGE, &self.data[base..base + PAGE_BYTES])?;
                    }
                    self.slots[i].dirty = false;
                    self.dirty_count -= 1;
                }
                self.slots[i].tag = None;
            }
        }
        Ok(())
    }

    /// A failed device write may have partially completed; drop cached entries.
    pub fn invalidate(&mut self, sector: u64, len: usize) {
        if self.slots.is_empty() {
            return;
        }
        for (page, _, _) in Self::chunks(sector, len) {
            let slot = &mut self.slots[page as usize % CACHE_PAGES];
            if slot.tag == Some(page) {
                if slot.dirty {
                    slot.dirty = false;
                    self.dirty_count -= 1;
                }
                slot.tag = None;
            }
        }
    }
}
