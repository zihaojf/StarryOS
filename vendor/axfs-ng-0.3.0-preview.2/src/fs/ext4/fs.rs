use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    cell::OnceCell,
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

use axdriver::AxBlockDevice;
use axfs_ng_vfs::{
    DirEntry, DirNode, Filesystem, FilesystemOps, Metadata, Reference, StatFs, VfsResult,
    path::MAX_NAME_LEN,
};
use kspin::{SpinNoPreempt as Mutex, SpinNoPreemptGuard as MutexGuard};
use lwext4_rust::{FsConfig, ffi::EXT4_ROOT_INO};

use super::{
    Ext4Disk, Inode,
    util::{LwExt4Filesystem, into_vfs_err},
};
use crate::highlevel::CachedFileShared;

const EXT4_CONFIG: FsConfig = FsConfig { bcache_size: 512 };

// Each mount retains at most 8 MiB
// of clean file data in addition to its block-device cache.
const CACHED_FILES: usize = 8;
const PAGES_PER_FILE: usize = 256;
const PAGE_BYTES: usize = 4096;
// Keep recently closed files' page caches alive across close/reopen,
// bounded by both file count (for lat_fs small files) and total pages (16 MiB).
const RETAINED_FILES: usize = 1024;
const RETAINED_MAX_PAGES: usize = 4096;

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
    metadata_cache: spin::Mutex<lru::LruCache<u32, Metadata>>,
    // Deferred file-size extensions from buffered writes, visible to stat/fstat
    // before the dirty pages are flushed to lwext4.
    pending_sizes: spin::Mutex<BTreeMap<u32, u64>>,
    // Strong references to recently closed files' page caches so reopen hits RAM
    // without synchronous writeback + re-read. Never locked while holding page_cache.
    retained_files: Mutex<RetainedCache>,
}

struct RetainedCache {
    files: lru::LruCache<u32, (usize, Arc<CachedFileShared>)>,
    total_pages: usize,
}

impl RetainedCache {
    fn new() -> Self {
        Self {
            files: lru::LruCache::new(NonZeroUsize::new(RETAINED_FILES).unwrap()),
            total_pages: 0,
        }
    }
}

impl Ext4Filesystem {
    pub fn new(dev: AxBlockDevice) -> VfsResult<Filesystem> {
        let ext4 =
            lwext4_rust::Ext4Filesystem::new(Ext4Disk::new(dev), EXT4_CONFIG).map_err(into_vfs_err)?;

        let fs = Arc::new(Self {
            inner: Mutex::new(ext4),
            missing_name: Mutex::new(MissingName {
                revision: 0,
                parent: 0,
                len: 0,
                name: [0; 255],
            }),
            root_dir: OnceCell::new(),
            revision: AtomicUsize::new(0),
            closed_mapping: Mutex::new(None),
            clean_pages: Mutex::new(lru::LruCache::new(NonZeroUsize::new(CACHED_FILES).unwrap())),
            metadata_cache: spin::Mutex::new(lru::LruCache::new(NonZeroUsize::new(256).unwrap())),
            pending_sizes: spin::Mutex::new(BTreeMap::new()),
            retained_files: Mutex::new(RetainedCache::new()),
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

    /// Acquire the filesystem mutation lock and advance the namespace revision.
    pub(crate) fn lock_for_update(&self) -> MutexGuard<'_, LwExt4Filesystem> {
        let guard = self.inner.lock();
        self.revision.fetch_add(1, Ordering::Release);
        guard
    }

    // Caller holds the filesystem mutation lock.
    pub(super) fn invalidate_metadata_inode(&self, ino: u32) {
        if let Some(mut cache) = self.metadata_cache.try_lock() {
            cache.pop(&ino);
        }
    }

    pub(super) fn invalidate_all_metadata(&self) {
        if let Some(mut cache) = self.metadata_cache.try_lock() {
            cache.clear();
        }
    }

    pub(crate) fn set_pending_size(&self, ino: u32, size: u64) {
        let mut map = self.pending_sizes.lock();
        let entry = map.entry(ino).or_insert(0);
        if size > *entry {
            *entry = size;
        }
        drop(map);
        if let Some(mut cache) = self.metadata_cache.try_lock()
            && let Some(meta) = cache.peek_mut(&ino)
            && size > meta.size
        {
            meta.size = size;
        }
    }

    pub(crate) fn clear_pending_size(&self, ino: u32) {
        self.pending_sizes.lock().remove(&ino);
    }

    pub(crate) fn pending_size(&self, ino: u32) -> Option<u64> {
        self.pending_sizes.lock().get(&ino).copied()
    }

    pub(crate) fn get_retained(&self, ino: u32) -> Option<Arc<CachedFileShared>> {
        self.retained_files
            .lock()
            .files
            .get(&ino)
            .map(|(_, shared)| shared.clone())
    }

    pub(crate) fn retain_shared(
        &self,
        ino: u32,
        shared: Arc<CachedFileShared>,
    ) -> Vec<(u32, Arc<CachedFileShared>)> {
        let pages = shared.page_count().max(1);
        let mut retained = self.retained_files.lock();
        if let Some((old_pages, _)) = retained.files.get_mut(&ino) {
            let prev = core::mem::replace(old_pages, pages);
            retained.total_pages = retained.total_pages.saturating_sub(prev) + pages;
            return Vec::new();
        }
        let mut evicted = Vec::new();
        while retained.files.len() >= RETAINED_FILES
            || (retained.total_pages + pages > RETAINED_MAX_PAGES && !retained.files.is_empty())
        {
            if let Some((ev_ino, (ev_pages, ev_shared))) = retained.files.pop_lru() {
                retained.total_pages = retained.total_pages.saturating_sub(ev_pages);
                evicted.push((ev_ino, ev_shared));
            } else {
                break;
            }
        }
        retained.files.put(ino, (pages, shared));
        retained.total_pages += pages;
        evicted
    }

    pub(crate) fn pop_retained(&self, ino: u32) -> Option<Arc<CachedFileShared>> {
        let mut retained = self.retained_files.lock();
        let (pages, shared) = retained.files.pop(&ino)?;
        retained.total_pages = retained.total_pages.saturating_sub(pages);
        Some(shared)
    }

    pub(crate) fn drain_retained(&self) -> Vec<(u32, Arc<CachedFileShared>)> {
        let mut retained = self.retained_files.lock();
        let mut items = Vec::with_capacity(retained.files.len());
        while let Some((ino, (_, shared))) = retained.files.pop_lru() {
            items.push((ino, shared));
        }
        retained.total_pages = 0;
        items
    }

    pub(crate) fn snapshot_retained(&self) -> Vec<(u32, Arc<CachedFileShared>)> {
        let retained = self.retained_files.lock();
        retained
            .files
            .iter()
            .map(|(&ino, (_, shared))| (ino, shared.clone()))
            .collect()
    }

    pub(crate) fn write_bytes_on_close(&self, ino: u32, data: &[u8], offset: u64) -> VfsResult<usize> {
        let mut fs = self.lock_for_update();
        self.invalidate_metadata_inode(ino);
        self.invalidate_pages(ino);
        fs.write_on_close(ino, data, offset).map_err(into_vfs_err)
    }

    pub(crate) fn ensure_len_raw(&self, ino: u32, end: u64) -> VfsResult<()> {
        let mut fs = self.lock();
        fs.ensure_len(ino, end, || {
            self.revision.fetch_add(1, Ordering::Release);
            self.invalidate_metadata_inode(ino);
            self.invalidate_pages(ino);
        })
        .map_err(into_vfs_err)
    }

    pub(crate) fn flush_retained_shared(&self, ino: u32, shared: &CachedFileShared) -> VfsResult<()> {
        shared.flush_dirty_ext4(self, ino)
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
        &self,
        parent: u32,
        name: &str,
    ) -> (MutexGuard<'_, LwExt4Filesystem>, bool) {
        let fs = self.inner.lock();
        let previous = self.revision.fetch_add(1, Ordering::Release);
        let miss = self.missing_name.lock();
        let absent = miss.revision == previous
            && miss.parent == parent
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
        let mut meta = self.metadata_cache.try_lock()?.get(&ino)?.clone();
        if let Some(pending) = self.pending_size(ino)
            && pending > meta.size
        {
            meta.size = pending;
        }
        Some(meta)
    }

    pub(crate) fn cache_metadata(&self, ino: u32, metadata: &Metadata) {
        // The caller still holds the filesystem lock. Never wait on a cache
        // reader that may have been preempted on this CPU.
        if let Some(mut cache) = self.metadata_cache.try_lock() {
            cache.put(ino, metadata.clone());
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
        for (ino, shared) in self.snapshot_retained() {
            self.flush_retained_shared(ino, &shared)?;
        }
        self.inner.lock().flush().map_err(into_vfs_err)
    }
}
