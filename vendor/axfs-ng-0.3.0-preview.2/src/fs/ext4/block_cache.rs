use alloc::vec::Vec;
use lwext4_rust::{EXT4_DEV_BSIZE, Ext4Result};

const PAGE_BYTES: usize = 4096;
const SECTORS_PER_PAGE: u64 = (PAGE_BYTES / EXT4_DEV_BSIZE) as u64;
const CACHE_PAGES: usize = 2048;

#[derive(Default)]
struct Slot {
    tag: Option<u64>,
    dirty: bool,
    bytes: Vec<u8>,
}

/// Write-back cache of device blocks, shared by all open files on the mount.
/// Pages are allocated on demand and recycled. Dirty pages are flushed on
/// eviction, explicit sync/flush, or unmount.
pub(super) struct BlockCache {
    slots: Vec<Slot>,
    dirty_count: usize,
}

impl BlockCache {
    pub fn new() -> Self {
        let mut slots = Vec::new();
        if slots.try_reserve_exact(CACHE_PAGES).is_ok() {
            slots.resize_with(CACHE_PAGES, Slot::default);
        }
        Self {
            slots,
            dirty_count: 0,
        }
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
        if self.slots.is_empty() {
            return false;
        }
        for (page, offset, n) in Self::chunks(sector, dst.len()) {
            let slot = &self.slots[page as usize % CACHE_PAGES];
            if slot.tag != Some(page) {
                return false;
            }
            let (out, tail) = dst.split_at_mut(n);
            out.copy_from_slice(&slot.bytes[offset..offset + n]);
            dst = tail;
        }
        true
    }

    fn equal_bytes(left: &[u8], right: &[u8]) -> bool {
        // Sector buffers are normally word-aligned. Compare machine words
        // directly; the freestanding bytewise memcmp is costly on full pages.
        // u64 accepts every bit pattern, and both slices are immutable.
        let (lh, lw, lt) = unsafe { left.align_to::<u64>() };
        let (rh, rw, rt) = unsafe { right.align_to::<u64>() };
        if lh.len() != rh.len() {
            return left == right;
        }
        lh == rh && lt == rt && lw.iter().zip(rw).all(|(a, b)| *a == *b)
    }

    /// Test against cached bytes. A partial or missing match must submit the
    /// write.
    pub fn matches(&self, sector: u64, mut src: &[u8]) -> bool {
        if self.slots.is_empty() || src.is_empty() {
            return false;
        }
        for (page, offset, n) in Self::chunks(sector, src.len()) {
            let slot = &self.slots[page as usize % CACHE_PAGES];
            if slot.tag != Some(page) || !Self::equal_bytes(&slot.bytes[offset..offset + n], &src[..n]) {
                return false;
            }
            src = &src[n..];
        }
        true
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
        // Check atomically whether all chunks can be absorbed without a read-modify-write.
        for (page, _, n) in Self::chunks(sector, src.len()) {
            let slot = &self.slots[page as usize % CACHE_PAGES];
            if slot.tag != Some(page) && n != PAGE_BYTES {
                return Ok(false);
            }
        }
        for (page, offset, n) in Self::chunks(sector, src.len()) {
            let slot = &mut self.slots[page as usize % CACHE_PAGES];
            let (input, tail) = src.split_at(n);
            src = tail;
            if slot.tag != Some(page) {
                if slot.dirty {
                    if let Some(old_page) = slot.tag {
                        flush_page(old_page * SECTORS_PER_PAGE, &slot.bytes)?;
                    }
                    slot.dirty = false;
                    self.dirty_count -= 1;
                }
                if slot.bytes.is_empty() {
                    if slot.bytes.try_reserve_exact(PAGE_BYTES).is_err() {
                        // Allocation failed: flush this chunk directly.
                        flush_page(page * SECTORS_PER_PAGE, input)?;
                        slot.tag = None;
                        continue;
                    }
                    slot.bytes.resize(PAGE_BYTES, 0);
                }
                slot.tag = Some(page);
            }
            slot.bytes[offset..offset + n].copy_from_slice(input);
            if !slot.dirty {
                slot.dirty = true;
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
        if self.slots.is_empty() {
            return Ok(());
        }
        for (page, offset, n) in Self::chunks(sector, src.len()) {
            let slot = &mut self.slots[page as usize % CACHE_PAGES];
            let (input, tail) = src.split_at(n);
            src = tail;
            if slot.tag != Some(page) {
                if n != PAGE_BYTES {
                    continue;
                }
                if slot.dirty {
                    if let Some(old_page) = slot.tag {
                        flush_page(old_page * SECTORS_PER_PAGE, &slot.bytes)?;
                    }
                    slot.dirty = false;
                    self.dirty_count -= 1;
                }
                if slot.bytes.is_empty() {
                    if slot.bytes.try_reserve_exact(PAGE_BYTES).is_err() {
                        continue;
                    }
                    slot.bytes.resize(PAGE_BYTES, 0);
                }
                slot.tag = Some(page);
            } else if n == PAGE_BYTES && slot.dirty {
                // Full page was just written directly to device, so it is clean.
                slot.dirty = false;
                self.dirty_count -= 1;
            }
            slot.bytes[offset..offset + n].copy_from_slice(input);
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
        for slot in &mut self.slots {
            if slot.dirty {
                if let Some(page) = slot.tag {
                    flush_page(page * SECTORS_PER_PAGE, &slot.bytes)?;
                }
                slot.dirty = false;
                self.dirty_count -= 1;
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
            let slot = &mut self.slots[page as usize % CACHE_PAGES];
            if slot.tag == Some(page) {
                if slot.dirty {
                    if n != PAGE_BYTES {
                        flush_page(page * SECTORS_PER_PAGE, &slot.bytes)?;
                    }
                    slot.dirty = false;
                    self.dirty_count -= 1;
                }
                slot.tag = None;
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
