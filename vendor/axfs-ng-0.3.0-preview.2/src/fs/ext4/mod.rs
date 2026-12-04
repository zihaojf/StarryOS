mod block_cache;
mod fs;
mod inode;
mod util;

#[allow(unused_imports)]
use axdriver::{AxBlockDevice, prelude::BlockDriverOps};
pub use fs::*;
pub use inode::*;
use lwext4_rust::{BlockDevice, Ext4Error, Ext4Result, ffi::EIO};

pub(crate) struct Ext4Disk {
    device: AxBlockDevice,
    cache: block_cache::BlockCache,
}

impl Ext4Disk {
    fn new(device: AxBlockDevice) -> Self {
        Self { device, cache: block_cache::BlockCache::new() }
    }
}

impl BlockDevice for Ext4Disk {
    fn read_blocks(&mut self, block_id: u64, buf: &mut [u8]) -> Ext4Result<usize> {
        if self.cache.read(block_id, buf) {
            #[cfg(feature = "profile")]
            crate::profile::inc_blk_cache_hit();
            return Ok(buf.len());
        }
        #[cfg(feature = "profile")]
        crate::profile::inc_blk_cache_miss();
        #[cfg(feature = "profile")]
        let _t0 = axhal::time::current_ticks();
        let res = self.device.read_block(block_id, buf);
        #[cfg(feature = "profile")]
        crate::profile::record_blk_read(axhal::time::current_ticks().saturating_sub(_t0));
        res.map_err(|_| Ext4Error::new(EIO as _, None))?;
        self.cache.remember(block_id, buf);
        Ok(buf.len())
    }

    fn write_blocks(&mut self, block_id: u64, buf: &[u8]) -> Ext4Result<usize> {
        if self.cache.matches(block_id, buf) {
            return Ok(buf.len());
        }
        #[cfg(feature = "profile")]
        let _t0 = axhal::time::current_ticks();
        let res = self.device.write_block(block_id, buf);
        #[cfg(feature = "profile")]
        crate::profile::record_blk_write(axhal::time::current_ticks().saturating_sub(_t0));
        if res.is_err() {
            self.cache.invalidate(block_id, buf.len());
            return Err(Ext4Error::new(EIO as _, None));
        }
        self.cache.remember(block_id, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> Ext4Result<()> {
        self.device.flush().map_err(|_| Ext4Error::new(EIO as _, None))
    }

    fn num_blocks(&self) -> Ext4Result<u64> {
        Ok(self.device.num_blocks())
    }
}
