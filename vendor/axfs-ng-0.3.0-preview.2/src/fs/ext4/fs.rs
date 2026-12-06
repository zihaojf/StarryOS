use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::OnceCell,
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

use axdriver::AxBlockDevice;
use axfs_ng_vfs::{
    DirEntry, DirNode, Filesystem, FilesystemOps, Reference, StatFs, VfsResult, Metadata, path::MAX_NAME_LEN,
};
use kspin::{SpinNoPreempt as Mutex, SpinNoPreemptGuard as MutexGuard};
use lwext4_rust::{FsConfig, ffi::EXT4_ROOT_INO};

use super::{
    Ext4Disk, Inode,
    util::{LwExt4Filesystem, into_vfs_err},
};

const EXT4_CONFIG: FsConfig = FsConfig { bcache_size: 256 };

// Each mount retains at most 8 MiB
// of clean file data in addition to its block-device cache.
const CACHED_FILES: usize = 8;
const PAGES_PER_FILE: usize = 256;
const PAGE_BYTES: usize = 4096;

type FilePages = lru::LruCache<u64, Vec<u8>>;

// Only ENOENT observations made under the filesystem lock are remembered.
// Every mutation advances the same revision before touching lwext4.
struct MissingName {
    revision: usize,
    parent: u32,
    len: usize,
    name: [u8; 255],
}

pub struct Ext4Filesystem {
    missing_name: Mutex<MissingName>,
    inner: Mutex<LwExt4Filesystem>,
    root_dir: OnceCell<DirEntry>,
    revision: AtomicUsize,
    // One recently mapped file per mount, at most 256 additional 4 KiB frames.
    closed_mapping: Mutex<Option<(u32, Arc<crate::highlevel::ClosedMapping>)>>,
    clean_pages: Mutex<lru::LruCache<u32, FilePages>>,
    metadata_cache: spin::Mutex<lru::LruCache<u32, (usize, Metadata)>>,
}

impl Ext4Filesystem {
    pub fn new(dev: AxBlockDevice) -> VfsResult<Filesystem> {
        let ext4 =
            lwext4_rust::Ext4Filesystem::new(Ext4Disk::new(dev), EXT4_CONFIG).map_err(into_vfs_err)?;

        let fs = Arc::new(Self {
            inner: Mutex::new(ext4),
            missing_name: Mutex::new(MissingName {
                revision: 0, parent: 0, len: 0, name: [0; 255],
            }),
            root_dir: OnceCell::new(),
            revision: AtomicUsize::new(0),
            closed_mapping: Mutex::new(None),
            clean_pages: Mutex::new(lru::LruCache::new(NonZeroUsize::new(CACHED_FILES).unwrap())),
            metadata_cache: spin::Mutex::new(lru::LruCache::new(NonZeroUsize::new(256).unwrap())),
        });
        let _ = fs.root_dir.set(DirEntry::new_dir(
            |this| DirNode::new(Inode::new(fs.clone(), EXT4_ROOT_INO, Some(this))),
            Reference::root(),
        ));
        Ok(Filesystem::new(fs))
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, LwExt4Filesystem> {
        self.inner.lock()
    }

    /// Invalidate inode metadata while holding the filesystem mutation lock.
    pub(crate) fn lock_for_update(&self) -> MutexGuard<'_, LwExt4Filesystem> {
        let guard = self.inner.lock();
        self.invalidate_metadata();
        guard
    }

    // Caller holds the filesystem mutation lock.
    pub(super) fn invalidate_metadata(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub(super) fn remember_missing(&self, parent: u32, name: &str) {
        let mut miss = self.missing_name.lock();
        if name.len() <= miss.name.len() {
            miss.name[..name.len()].copy_from_slice(name.as_bytes());
            miss.len = name.len();
            miss.parent = parent;
            miss.revision = self.revision();
        }
    }

    pub(super) fn lock_for_create(
        &self, parent: u32, name: &str,
    ) -> (MutexGuard<'_, LwExt4Filesystem>, bool) {
        let fs = self.inner.lock();
        let previous = self.revision.fetch_add(1, Ordering::Release);
        let miss = self.missing_name.lock();
        let absent = miss.revision == previous && miss.parent == parent
            && &miss.name[..miss.len] == name.as_bytes();
        (fs, absent)
    }

    pub(super) fn read_page(&self, ino: u32, dst: &mut [u8], offset: u64) -> VfsResult<usize> {
        let mut fs = self.lock();
        if dst.len() != PAGE_BYTES || offset % PAGE_BYTES as u64 != 0 {
            return fs.read_at(ino, dst, offset).map_err(into_vfs_err);
        }
        let mut cache = self.clean_pages.lock();
        if let Some(data) = cache.get_mut(&ino).and_then(|pages| pages.get(&offset)) {
            dst.copy_from_slice(data);
            return Ok(PAGE_BYTES);
        }
        drop(cache);
        let n = fs.read_at(ino, dst, offset).map_err(into_vfs_err)?;
        if n == PAGE_BYTES {
            let mut cache = self.clean_pages.lock();
            let pages = cache.get_or_insert_mut(ino, || {
                lru::LruCache::new(NonZeroUsize::new(PAGES_PER_FILE).unwrap())
            });
            let mut data = if pages.len() == PAGES_PER_FILE {
                pages.pop_lru().unwrap().1
            } else {
                Vec::new()
            };
            data.clear();
            if data.try_reserve_exact(n).is_ok() {
                data.extend_from_slice(dst);
                pages.put(offset, data);
            }
        }
        Ok(n)
    }

    pub(super) fn mapping_slot(&self, ino: u32) -> Arc<crate::highlevel::ClosedMapping> {
        let mut current = self.closed_mapping.lock();
        if let Some((owner, slot)) = &*current && *owner == ino {
            return slot.clone();
        }
        let slot = Arc::new(crate::highlevel::ClosedMapping::new(None));
        *current = Some((ino, slot.clone()));
        slot
    }

    // Called under the filesystem lock, also on paths that may partially fail.
    pub(super) fn invalidate_pages(&self, ino: u32) {
        let mut current = self.closed_mapping.lock();
        if current.as_ref().is_some_and(|(owner, _)| *owner == ino) {
            current.take();
        }
        self.clean_pages.lock().pop(&ino);
    }

    // A failed unlink or rename can already have reclaimed a destination inode.
    // Drop clean copies before the operation without doing an extra directory lookup.
    pub(super) fn invalidate_namespace_pages(&self) {
        self.closed_mapping.lock().take();
        self.clean_pages.lock().clear();
    }

    fn revision(&self) -> usize {
        self.revision.load(Ordering::Acquire)
    }

    /// Cached by inode number so metadata survives transient pathname lookups.
    /// Cache hits can bypass the filesystem lock. A contended cache is a miss.
    pub(crate) fn cached_metadata(&self, ino: u32) -> Option<Metadata> {
        self.metadata_cache.try_lock()?.get(&ino)
            .filter(|(revision, _)| *revision == self.revision())
            .map(|(_, metadata)| metadata.clone())
    }

    pub(crate) fn cache_metadata(&self, ino: u32, metadata: &Metadata) {
        // The caller still holds the filesystem lock. Never wait on a cache
        // reader that may have been preempted on this CPU.
        if let Some(mut cache) = self.metadata_cache.try_lock() {
            cache.put(ino, (self.revision(), metadata.clone()));
        }
    }
}

unsafe impl Send for Ext4Filesystem {}

unsafe impl Sync for Ext4Filesystem {}

impl FilesystemOps for Ext4Filesystem {
    fn name(&self) -> &str {
        "ext4"
    }

    fn root_dir(&self) -> DirEntry {
        self.root_dir.get().unwrap().clone()
    }

    fn stat(&self) -> VfsResult<StatFs> {
        let mut fs = self.lock();
        let stat = fs.stat().map_err(into_vfs_err)?;
        Ok(StatFs {
            fs_type: 0xef53,
            block_size: stat.block_size as _,
            blocks: stat.blocks_count,
            blocks_free: stat.free_blocks_count,
            blocks_available: stat.free_blocks_count,

            file_count: stat.inodes_count as _,
            free_file_count: stat.free_inodes_count as _,

            name_length: MAX_NAME_LEN as _,
            fragment_size: 0,
            mount_flags: 0,
        })
    }

    fn flush(&self) -> VfsResult<()> {
        self.inner.lock().flush().map_err(into_vfs_err)
    }
}
