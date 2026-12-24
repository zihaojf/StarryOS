mod block_cache;
mod fs;
mod inode;
mod util;

#[allow(unused_imports)]
use axdriver::{AxBlockDevice, prelude::BlockDriverOps};
pub use fs::*;
pub use inode::*;
pub(crate) use util::LwExt4Filesystem;
use core::ops::Range;
use alloc::vec::Vec;
use lwext4_rust::{BlockDevice, Ext4Error, Ext4Result, EXT4_DEV_BSIZE, ffi::EIO};

static ZEROES: [u8; 64 * 1024] = [0; 64 * 1024];

pub(crate) struct Ext4Disk {
    device: AxBlockDevice,
    device_dirty: bool,
    cache: block_cache::BlockCache,
    // Pending aligned zero writes, in device sectors. All unrelated writes
    // drain this range first so allocation metadata cannot overtake its data.
    zeroes: Range<u64>,
    // Reused for a short data write into a pending zero-filled block.
    write_buf: Vec<u8>,
}

impl Ext4Disk {
    fn new(device: AxBlockDevice) -> Self {
        Self {
            device,
            device_dirty: false,
            cache: block_cache::BlockCache::new(),
            zeroes: 0..0,
            write_buf: Vec::new(),
        }
    }

    fn drain_zeroes(&mut self) -> Ext4Result<()> {
        while !self.zeroes.is_empty() {
            let count = (self.zeroes.end - self.zeroes.start)
                .min((ZEROES.len() / EXT4_DEV_BSIZE) as u64);
            self.write_device(self.zeroes.start, &ZEROES[..count as usize * EXT4_DEV_BSIZE])?;
            self.zeroes.start += count;
        }
        Ok(())
    }

    fn write_raw(
        device: &mut AxBlockDevice,
        device_dirty: &mut bool,
        block_id: u64,
        buf: &[u8],
    ) -> Ext4Result<()> {
        *device_dirty = true;
        #[cfg(feature = "profile")]
        let _t0 = axhal::time::current_ticks();
        let res = device.write_block(block_id, buf);
        #[cfg(feature = "profile")]
        crate::profile::record_blk_write(axhal::time::current_ticks().saturating_sub(_t0));
        res.map_err(|_| Ext4Error::new(EIO as _, None))
    }

    fn write_device(&mut self, block_id: u64, buf: &[u8]) -> Ext4Result<()> {
        if Self::write_raw(&mut self.device, &mut self.device_dirty, block_id, buf).is_err() {
            self.cache.invalidate(block_id, buf.len());
            return Err(Ext4Error::new(EIO as _, None));
        }
        let device = &mut self.device;
        let device_dirty = &mut self.device_dirty;
        self.cache
            .remember(block_id, buf, |sec, data| Self::write_raw(device, device_dirty, sec, data))?;
        Ok(())
    }

    fn flush_cache(&mut self) -> Ext4Result<()> {
        let device = &mut self.device;
        let device_dirty = &mut self.device_dirty;
        self.cache
            .flush_all(|sec, data| Self::write_raw(device, device_dirty, sec, data))
    }
}

impl BlockDevice for Ext4Disk {
    fn read_blocks(&mut self, block_id: u64, buf: &mut [u8]) -> Ext4Result<usize> {
        let end = block_id.saturating_add(buf.len().div_ceil(EXT4_DEV_BSIZE) as u64);
        if !self.zeroes.is_empty() && block_id < self.zeroes.end && end > self.zeroes.start {
            if block_id >= self.zeroes.start && end <= self.zeroes.end {
                buf.fill(0);
                return Ok(buf.len());
            }
            self.drain_zeroes()?;
        }
        if self.cache.read(block_id, buf) {
            #[cfg(feature = "profile")]
            crate::profile::inc_blk_cache_hit();
            return Ok(buf.len());
        }
        let device = &mut self.device;
        let device_dirty = &mut self.device_dirty;
        self.cache.prepare_read(block_id, buf.len(), |sec, data| {
            Self::write_raw(device, device_dirty, sec, data)
        })?;
        #[cfg(feature = "profile")]
        crate::profile::inc_blk_cache_miss();
        #[cfg(feature = "profile")]
        let _t0 = axhal::time::current_ticks();
        let res = self.device.read_block(block_id, buf);
        #[cfg(feature = "profile")]
        crate::profile::record_blk_read(axhal::time::current_ticks().saturating_sub(_t0));
        res.map_err(|_| Ext4Error::new(EIO as _, None))?;
        let device = &mut self.device;
        let device_dirty = &mut self.device_dirty;
        self.cache
            .remember(block_id, buf, |sec, data| Self::write_raw(device, device_dirty, sec, data))?;
        Ok(buf.len())
    }

    fn write_blocks(&mut self, block_id: u64, buf: &[u8]) -> Ext4Result<usize> {
        let end = block_id.saturating_add((buf.len() / EXT4_DEV_BSIZE) as u64);
        if !buf.is_empty() && buf.len() <= ZEROES.len() && buf.len() % EXT4_DEV_BSIZE == 0
            && end <= self.device.num_blocks()
            && is_zero_block(buf)
        {
            if !self.zeroes.is_empty() && (end < self.zeroes.start || block_id > self.zeroes.end) {
                self.drain_zeroes()?;
            }
            if self.zeroes.is_empty() {
                if self.cache.matches(block_id, buf) {
                    return Ok(buf.len());
                }
                self.zeroes = block_id..end;
            } else {
                self.zeroes = self.zeroes.start.min(block_id)..self.zeroes.end.max(end);
            }
            let device = &mut self.device;
            let device_dirty = &mut self.device_dirty;
            self.cache
                .invalidate_with(block_id, buf.len(), |sec, data| {
                    Self::write_raw(device, device_dirty, sec, data)
                })?;
            return Ok(buf.len());
        }
        if !self.zeroes.is_empty() {
            if block_id <= self.zeroes.start && end >= self.zeroes.end {
                // This write supplies every pending sector, including the
                // case where it also overwrites sectors outside the run.
                let device = &mut self.device;
                let device_dirty = &mut self.device_dirty;
                if self.cache.write_back(block_id, buf, |sec, data| {
                    Self::write_raw(device, device_dirty, sec, data)
                })? {
                    self.zeroes = 0..0;
                    return Ok(buf.len());
                }
                self.write_device(block_id, buf)?;
                self.zeroes = 0..0;
                return Ok(buf.len());
            }
            let pending_sectors = self.zeroes.end - self.zeroes.start;
            if block_id >= self.zeroes.start && end <= self.zeroes.end
                && buf.len() % EXT4_DEV_BSIZE == 0 && end > block_id
                && pending_sectors <= (4096 / EXT4_DEV_BSIZE) as u64
            {
                // Materialize the full block once. Bytes outside the user's
                // write are known zero, even if the disk still holds old data.
                let bytes = pending_sectors as usize * EXT4_DEV_BSIZE;
                let start = self.zeroes.start;
                let offset = (block_id - start) as usize * EXT4_DEV_BSIZE;
                let mut scratch = core::mem::take(&mut self.write_buf);
                scratch.clear();
                if scratch.try_reserve_exact(bytes).is_ok() {
                    scratch.resize(bytes, 0);
                    scratch[offset..offset + buf.len()].copy_from_slice(buf);
                    let device = &mut self.device;
                    let device_dirty = &mut self.device_dirty;
                    let buffered = self.cache.write_back(start, &scratch, |sec, data| {
                        Self::write_raw(device, device_dirty, sec, data)
                    });
                    let result = match buffered {
                        Ok(true) => Ok(()),
                        Ok(false) => self.write_device(start, &scratch),
                        Err(err) => Err(err),
                    };
                    self.write_buf = scratch;
                    result?;
                    self.zeroes = 0..0;
                    return Ok(buf.len());
                }
                self.write_buf = scratch;
            }
            // A write replacing the front of the pending run also establishes
            // those sectors. Retire them only after the device accepts it.
            if block_id == self.zeroes.start && end <= self.zeroes.end && end > block_id {
                let device = &mut self.device;
                let device_dirty = &mut self.device_dirty;
                if !self.cache.write_back(block_id, buf, |sec, data| {
                    Self::write_raw(device, device_dirty, sec, data)
                })? {
                    self.write_device(block_id, buf)?;
                }
                self.zeroes.start = end;
                return Ok(buf.len());
            }
            self.drain_zeroes()?;
        }
        if self.cache.matches(block_id, buf) {
            return Ok(buf.len());
        }
        let device = &mut self.device;
        let device_dirty = &mut self.device_dirty;
        if self.cache.write_back(block_id, buf, |sec, data| {
            Self::write_raw(device, device_dirty, sec, data)
        })? {
            return Ok(buf.len());
        }
        self.write_device(block_id, buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> Ext4Result<()> {
        self.drain_zeroes()?;
        self.flush_cache()?;
        if self.device_dirty {
            self.device.flush().map_err(|_| Ext4Error::new(EIO as _, None))?;
            self.device_dirty = false;
        }
        Ok(())
    }

    fn num_blocks(&self) -> Ext4Result<u64> {
        Ok(self.device.num_blocks())
    }
}

impl Drop for Ext4Disk {
    fn drop(&mut self) {
        if let Err(err) = self.drain_zeroes() {
            log::error!("ext4: pending zero write failed at unmount: {err}");
        }
        if let Err(err) = self.flush_cache() {
            log::error!("ext4: pending block cache flush failed at unmount: {err}");
        }
    }
}

fn is_zero_block(bytes: &[u8]) -> bool {
    // Every bit pattern is valid for u64. align_to leaves unaligned bytes in the ends.
    let (prefix, words, suffix) = unsafe { bytes.align_to::<u64>() };
    prefix.iter().all(|&b| b == 0)
        && words.iter().all(|&word| word == 0)
        && suffix.iter().all(|&b| b == 0)
}
