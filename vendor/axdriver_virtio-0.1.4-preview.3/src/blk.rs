use axdriver_base::{BaseDriverOps, DevResult, DeviceType};
use axdriver_block::BlockDriverOps;
use virtio_drivers::{device::blk::VirtIOBlk as InnerDev, transport::Transport, Hal};

use crate::as_dev_err;

/// The VirtIO block device driver.
pub struct VirtIoBlkDev<H: Hal, T: Transport> {
    inner: InnerDev<H, T>,
    wait_fn: fn(),
}

unsafe impl<H: Hal, T: Transport> Send for VirtIoBlkDev<H, T> {}
unsafe impl<H: Hal, T: Transport> Sync for VirtIoBlkDev<H, T> {}

impl<H: Hal, T: Transport> VirtIoBlkDev<H, T> {
    /// Creates a new driver instance and initializes the device, or returns
    /// an error if any step fails.
    pub fn try_new(transport: T) -> DevResult<Self> {
        Ok(Self {
            inner: InnerDev::new(transport).map_err(as_dev_err)?,
            wait_fn: core::hint::spin_loop,
        })
    }

    /// Sets a custom wait callback invoked while polling for completion.
    pub fn with_wait_fn(mut self, wait_fn: fn()) -> Self {
        self.wait_fn = wait_fn;
        self
    }
}

impl<H: Hal, T: Transport> BaseDriverOps for VirtIoBlkDev<H, T> {
    fn device_name(&self) -> &str {
        "virtio-blk"
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Block
    }
}

impl<H: Hal, T: Transport> BlockDriverOps for VirtIoBlkDev<H, T> {
    #[inline]
    fn num_blocks(&self) -> u64 {
        self.inner.capacity()
    }

    #[inline]
    fn block_size(&self) -> usize {
        virtio_drivers::device::blk::SECTOR_SIZE
    }

    fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> DevResult {
        let mut waited = false;
        let wait_fn = self.wait_fn;
        let res = self.inner.read_blocks_with(block_id as _, buf, || {
            waited = true;
            wait_fn();
        });
        if waited {
            self.inner.ack_interrupt();
        }
        res.map_err(as_dev_err)
    }

    fn write_block(&mut self, block_id: u64, buf: &[u8]) -> DevResult {
        let mut waited = false;
        let wait_fn = self.wait_fn;
        let res = self.inner.write_blocks_with(block_id as _, buf, || {
            waited = true;
            wait_fn();
        });
        if waited {
            self.inner.ack_interrupt();
        }
        res.map_err(as_dev_err)
    }

    fn flush(&mut self) -> DevResult {
        let mut waited = false;
        let wait_fn = self.wait_fn;
        let res = self.inner.flush_with(|| {
            waited = true;
            wait_fn();
        });
        if waited {
            self.inner.ack_interrupt();
        }
        res.map_err(as_dev_err)
    }
}
