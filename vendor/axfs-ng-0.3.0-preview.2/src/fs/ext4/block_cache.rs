use alloc::vec::Vec;
use lwext4_rust::EXT4_DEV_BSIZE;

const PAGE_BYTES: usize = 4096;
const SECTORS_PER_PAGE: u64 = (PAGE_BYTES / EXT4_DEV_BSIZE) as u64;
const CACHE_PAGES: usize = 2048;

#[derive(Default)]
struct Slot {
    tag: Option<u64>,
    bytes: Vec<u8>,
}

/// Clean copies of device blocks, shared by all open files on the mount.
/// Pages are allocated on demand and recycled. A collision or allocation
/// failure only costs a cache miss.
pub(super) struct BlockCache(Vec<Slot>);

impl BlockCache {
    pub fn new() -> Self {
        let mut slots = Vec::new();
        if slots.try_reserve_exact(CACHE_PAGES).is_ok() {
            slots.resize_with(CACHE_PAGES, Slot::default);
        }
        Self(slots)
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
        if self.0.is_empty() {
            return false;
        }
        for (page, offset, n) in Self::chunks(sector, dst.len()) {
            let slot = &self.0[page as usize % CACHE_PAGES];
            if slot.tag != Some(page) {
                return false;
            }
            let (out, tail) = dst.split_at_mut(n);
            out.copy_from_slice(&slot.bytes[offset..offset + n]);
            dst = tail;
        }
        true
    }

    /// Called after the whole device operation succeeded. Partial transfers
    /// can refresh an existing page but cannot establish the other bytes.
    pub fn remember(&mut self, sector: u64, mut src: &[u8]) {
        if self.0.is_empty() {
            return;
        }
        for (page, offset, n) in Self::chunks(sector, src.len()) {
            let slot = &mut self.0[page as usize % CACHE_PAGES];
            let (input, tail) = src.split_at(n);
            src = tail;
            if slot.tag != Some(page) {
                if n != PAGE_BYTES {
                    continue;
                }
                if slot.bytes.is_empty() {
                    if slot.bytes.try_reserve_exact(PAGE_BYTES).is_err() {
                        continue;
                    }
                    slot.bytes.resize(PAGE_BYTES, 0);
                }
                slot.tag = Some(page);
            }
            slot.bytes[offset..offset + n].copy_from_slice(input);
        }
    }

    /// A failed device write may have partially completed.
    pub fn invalidate(&mut self, sector: u64, len: usize) {
        if self.0.is_empty() {
            return;
        }
        for (page, _, _) in Self::chunks(sector, len) {
            let slot = &mut self.0[page as usize % CACHE_PAGES];
            if slot.tag == Some(page) {
                slot.tag = None;
            }
        }
    }
}
