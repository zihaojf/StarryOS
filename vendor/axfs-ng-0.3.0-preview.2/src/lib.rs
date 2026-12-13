//! ArceOS filesystem module.
//!
//! Provides high-level filesystem operations built on top of the VFS layer,
//! including file I/O with page caching, directory traversal, and
//! `std::fs`-like APIs.

#![cfg_attr(all(not(test), not(doc)), no_std)]
#![feature(doc_cfg)]
#![allow(clippy::new_ret_no_self)]

extern crate alloc;

#[macro_use]
extern crate log;

use axdriver::{AxBlockDevice, AxDeviceContainer, prelude::*};

mod fs;

mod bytes;
use bytes::equal_bytes;

mod highlevel;
pub use highlevel::*;

#[cfg(feature = "profile")]
pub mod profile {
    use core::sync::atomic::{AtomicU64, Ordering};

    // Mount-time configuration gauges survive a profiling interval reset.
    pub(crate) static LAST_MOUNT_PAGE_LIMIT: AtomicU64 = AtomicU64::new(0);
    pub(crate) static LAST_MOUNT_FILE_LIMIT: AtomicU64 = AtomicU64::new(0);

    pub fn ext4_last_mount_limits() -> (u64, u64) {
        (LAST_MOUNT_PAGE_LIMIT.load(Ordering::Relaxed), LAST_MOUNT_FILE_LIMIT.load(Ordering::Relaxed))
    }

    pub(crate) static RETAINED_LRU_EVICTIONS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static MATERIALIZED_FILE_LIMIT: AtomicU64 = AtomicU64::new(0);
    pub(crate) static MATERIALIZED_BYTE_LIMIT: AtomicU64 = AtomicU64::new(0);
    pub(crate) static MATERIALIZED_OTHER: AtomicU64 = AtomicU64::new(0);
    static BLK_READ_OPS: AtomicU64 = AtomicU64::new(0);
    static BLK_READ_TICKS: AtomicU64 = AtomicU64::new(0);
    static BLK_WRITE_OPS: AtomicU64 = AtomicU64::new(0);
    static BLK_WRITE_TICKS: AtomicU64 = AtomicU64::new(0);
    static BLK_CACHE_HIT: AtomicU64 = AtomicU64::new(0);
    static BLK_CACHE_MISS: AtomicU64 = AtomicU64::new(0);
    static PAGE_CACHE_HIT: AtomicU64 = AtomicU64::new(0);
    static PAGE_CACHE_MISS: AtomicU64 = AtomicU64::new(0);
    static VFS_LOOKUP_OPS: AtomicU64 = AtomicU64::new(0);
    static VFS_LOOKUP_TICKS: AtomicU64 = AtomicU64::new(0);

    #[inline(always)]
    pub(crate) fn record_blk_read(ticks: u64) {
        BLK_READ_OPS.fetch_add(1, Ordering::Relaxed);
        BLK_READ_TICKS.fetch_add(ticks, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn record_blk_write(ticks: u64) {
        BLK_WRITE_OPS.fetch_add(1, Ordering::Relaxed);
        BLK_WRITE_TICKS.fetch_add(ticks, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn inc_blk_cache_hit() {
        BLK_CACHE_HIT.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn inc_blk_cache_miss() {
        BLK_CACHE_MISS.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn inc_page_cache_hit() {
        PAGE_CACHE_HIT.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn inc_page_cache_miss() {
        PAGE_CACHE_MISS.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn record_vfs_lookup(ticks: u64) {
        VFS_LOOKUP_OPS.fetch_add(1, Ordering::Relaxed);
        VFS_LOOKUP_TICKS.fetch_add(ticks, Ordering::Relaxed);
    }

    pub fn blk_read_ops() -> u64 {
        BLK_READ_OPS.load(Ordering::Relaxed)
    }

    pub fn blk_read_ticks() -> u64 {
        BLK_READ_TICKS.load(Ordering::Relaxed)
    }

    pub fn blk_write_ops() -> u64 {
        BLK_WRITE_OPS.load(Ordering::Relaxed)
    }

    pub fn blk_write_ticks() -> u64 {
        BLK_WRITE_TICKS.load(Ordering::Relaxed)
    }

    pub fn blk_cache_hit() -> u64 {
        BLK_CACHE_HIT.load(Ordering::Relaxed)
    }

    pub fn blk_cache_miss() -> u64 {
        BLK_CACHE_MISS.load(Ordering::Relaxed)
    }

    pub fn page_cache_hit() -> u64 {
        PAGE_CACHE_HIT.load(Ordering::Relaxed)
    }

    pub fn page_cache_miss() -> u64 {
        PAGE_CACHE_MISS.load(Ordering::Relaxed)
    }

    pub fn vfs_lookup_ops() -> u64 {
        VFS_LOOKUP_OPS.load(Ordering::Relaxed)
    }

    pub fn vfs_lookup_ticks() -> u64 {
        VFS_LOOKUP_TICKS.load(Ordering::Relaxed)
    }

    /// Retained LRU victims and completed delayed-inode publications by cause.
    pub fn ext4_pressure_counts() -> [u64; 4] {
        [&RETAINED_LRU_EVICTIONS, &MATERIALIZED_FILE_LIMIT, &MATERIALIZED_BYTE_LIMIT, &MATERIALIZED_OTHER]
            .map(|counter| counter.load(Ordering::Relaxed))
    }

    pub fn reset() {
        RETAINED_LRU_EVICTIONS.store(0, Ordering::Relaxed);
        MATERIALIZED_FILE_LIMIT.store(0, Ordering::Relaxed);
        MATERIALIZED_BYTE_LIMIT.store(0, Ordering::Relaxed);
        MATERIALIZED_OTHER.store(0, Ordering::Relaxed);
        BLK_READ_OPS.store(0, Ordering::Relaxed);
        BLK_READ_TICKS.store(0, Ordering::Relaxed);
        BLK_WRITE_OPS.store(0, Ordering::Relaxed);
        BLK_WRITE_TICKS.store(0, Ordering::Relaxed);
        BLK_CACHE_HIT.store(0, Ordering::Relaxed);
        BLK_CACHE_MISS.store(0, Ordering::Relaxed);
        PAGE_CACHE_HIT.store(0, Ordering::Relaxed);
        PAGE_CACHE_MISS.store(0, Ordering::Relaxed);
        VFS_LOOKUP_OPS.store(0, Ordering::Relaxed);
        VFS_LOOKUP_TICKS.store(0, Ordering::Relaxed);
    }
}

/// Initializes the filesystem subsystem using the first available block device.
pub fn init_filesystems(mut block_devs: AxDeviceContainer<AxBlockDevice>) {
    info!("Initialize filesystem subsystem...");

    let dev = block_devs.take_one().expect("No block device found!");
    info!("  use block device 0: {:?}", dev.device_name());

    let fs = fs::new_default(dev).expect("Failed to initialize filesystem");
    info!("  filesystem type: {:?}", fs.name());

    let mp = axfs_ng_vfs::Mountpoint::new_root(&fs);
    ROOT_FS_CONTEXT.call_once(|| FsContext::new(mp.root_location()));
}
