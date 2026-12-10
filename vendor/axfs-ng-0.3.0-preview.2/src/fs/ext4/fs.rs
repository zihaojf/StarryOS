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

const EXT4_CONFIG: FsConfig = FsConfig { bcache_size: 2048 };

// Each mount retains at most 8 MiB
// of clean file data in addition to its block-device cache.
const CACHED_FILES: usize = 8;
const PAGES_PER_FILE: usize = 256;
const PAGE_BYTES: usize = 4096;
// Keep recently closed files' page caches alive across close/reopen,
// bounded by both file count (for lat_fs small files) and total pages (64 MiB).
const RETAINED_FILES: usize = 4096;
const RETAINED_MAX_PAGES: usize = 16384;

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
    namespace_epoch: AtomicUsize,
    // One recently mapped file per mount, at most 256 additional 4 KiB frames.
    closed_mapping: Mutex<Option<(u32, Arc<crate::highlevel::ClosedMapping>)>>,
    clean_pages: Mutex<lru::LruCache<u32, FilePages>>,
    metadata_cache: Mutex<lru::LruCache<u32, Metadata>>,
    // Deferred file-size extensions from buffered writes, visible to stat/fstat
    // before the dirty pages are flushed to lwext4.
    pending_sizes: spin::Mutex<BTreeMap<u32, u64>>,
    pending_sizes_len: AtomicUsize,
    // Strong references to recently closed files' page caches so reopen hits RAM
    // without synchronous writeback + re-read. Never locked while holding page_cache.
    retained_files: Mutex<RetainedCache>,
    // Serializes detached writeback with last unlink and inode-number reuse.
    pub(super) retained_io: axsync::Mutex<()>,
    #[cfg(feature = "times")]
    pending_closes: Mutex<BTreeMap<u32, Arc<CachedFileShared>>>,
    #[cfg(feature = "times")]
    pending_closes_len: AtomicUsize,
}

struct RetainedCache {
    files: lru::LruCache<u32, (usize, Arc<CachedFileShared>)>,
    total_pages: usize,
    // On an I/O error keep both the dirty cache and its inode alive for retry.
    failed: BTreeMap<u32, (Arc<CachedFileShared>, Arc<()>)>,
}

impl RetainedCache {
    fn new() -> Self {
        Self {
            files: lru::LruCache::new(NonZeroUsize::new(RETAINED_FILES).unwrap()),
            total_pages: 0,
            failed: BTreeMap::new(),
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
            namespace_epoch: AtomicUsize::new(0),
            closed_mapping: Mutex::new(None),
            clean_pages: Mutex::new(lru::LruCache::new(NonZeroUsize::new(CACHED_FILES).unwrap())),
            metadata_cache: Mutex::new(lru::LruCache::new(NonZeroUsize::new(256).unwrap())),
            pending_sizes: spin::Mutex::new(BTreeMap::new()),
            pending_sizes_len: AtomicUsize::new(0),
            retained_files: Mutex::new(RetainedCache::new()),
            retained_io: Default::default(),
            #[cfg(feature = "times")]
            pending_closes: Default::default(),
            #[cfg(feature = "times")]
            pending_closes_len: AtomicUsize::new(0),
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
        self.metadata_cache.lock().pop(&ino);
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
        self.pending_sizes_len.store(map.len(), Ordering::Release);
        drop(map);
        if let Some(mut cache) = self.metadata_cache.try_lock()
            && let Some(meta) = cache.peek_mut(&ino)
            && size > meta.size
        {
            meta.size = size;
        }
    }

    pub(crate) fn clear_pending_size(&self, ino: u32) {
        if self.pending_sizes_len.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut map = self.pending_sizes.lock();
        if map.remove(&ino).is_some() {
            self.pending_sizes_len.store(map.len(), Ordering::Release);
        }
    }

    pub(crate) fn pending_size(&self, ino: u32) -> Option<u64> {
        if self.pending_sizes_len.load(Ordering::Acquire) == 0 {
            return None;
        }
        self.pending_sizes.lock().get(&ino).copied()
    }

    pub(crate) fn get_retained(&self, ino: u32) -> Option<Arc<CachedFileShared>> {
        let mut retained = self.retained_files.lock();
        retained.files.get(&ino).map(|(_, shared)| shared.clone())
            .or_else(|| retained.failed.get(&ino).map(|(shared, _)| shared.clone()))
    }

    pub(crate) fn retain_shared(
        &self,
        ino: u32,
        shared: Arc<CachedFileShared>,
    ) -> Vec<(u32, Arc<CachedFileShared>)> {
        let pages = shared.page_count().max(1);
        let mut retained = self.retained_files.lock();
        if retained.failed.contains_key(&ino) {
            return Vec::new();
        }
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
        let Some((pages, shared)) = retained.files.pop(&ino) else {
            return retained.failed.get(&ino).map(|(shared, _)| shared.clone());
        };
        retained.total_pages = retained.total_pages.saturating_sub(pages);
        Some(shared)
    }

    pub(crate) fn snapshot_retained(&self) -> Vec<(u32, Arc<CachedFileShared>)> {
        let retained = self.retained_files.lock();
        retained
            .files
            .iter()
            .map(|(&ino, (_, shared))| (ino, shared.clone()))
            .chain(retained.failed.iter().map(|(&ino, (shared, _))| (ino, shared.clone())))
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

    #[cfg(feature = "times")]
    pub(super) fn defer_times(&self, ino: u32, shared: &Arc<CachedFileShared>,
                              atime: Option<core::time::Duration>, mtime: core::time::Duration) {
        let mut pending = self.pending_closes.lock();
        let previous_atime = pending.get(&ino).and_then(|old| old.close_times.lock().0);
        let times = (atime.or(previous_atime), mtime);
        *shared.close_times.lock() = times;
        if let Some(meta) = self.metadata_cache.lock().peek_mut(&ino) {
            if let Some(time) = times.0 { meta.atime = time; }
            meta.mtime = mtime;
            meta.ctime = mtime;
        }
        pending.insert(ino, shared.clone());
        self.pending_closes_len
            .store(pending.len(), Ordering::Release);
    }

    #[cfg(feature = "times")]
    pub(super) fn discard_times(&self, ino: u32) {
        if self.pending_closes_len.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut pending = self.pending_closes.lock();
        if pending.remove(&ino).is_some() {
            self.pending_closes_len
                .store(pending.len(), Ordering::Release);
        }
    }

    #[cfg(feature = "times")]
    pub(super) fn overlay_times(&self, ino: u32, meta: &mut Metadata) {
        if self.pending_closes_len.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(shared) = self.pending_closes.lock().get(&ino) {
            let (atime, mtime) = *shared.close_times.lock();
            if let Some(time) = atime { meta.atime = time; }
            meta.mtime = mtime;
            meta.ctime = mtime;
        }
    }

    #[cfg(feature = "times")]
    pub(super) fn flush_times(&self, fs: &mut LwExt4Filesystem, ino: u32) -> VfsResult<()> {
        if self.pending_closes_len.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        // The caller's filesystem lock serializes publication, writeback and
        // explicit attribute changes. Do not hold the registry lock during I/O.
        let pending = self.pending_closes.lock().get(&ino).cloned();
        if let Some(shared) = pending {
            let (atime, mtime) = *shared.close_times.lock();
            fs.write_close_times(ino, atime, mtime).map_err(into_vfs_err)?;
            self.invalidate_metadata_inode(ino);
            let mut map = self.pending_closes.lock();
            if map.remove(&ino).is_some() {
                self.pending_closes_len.store(map.len(), Ordering::Release);
            }
        }
        Ok(())
    }

    pub(crate) fn flush_retained_shared(&self, ino: u32, shared: &Arc<CachedFileShared>) -> VfsResult<()> {
        let result = shared.flush_dirty_ext4(self, ino).and_then(|()| {
            #[cfg(feature = "times")]
            self.flush_times(&mut self.lock(), ino)?;
            Ok(())
        });
        if result.is_err() {
            let pin = self.lock().pin(ino);
            let mut retained = self.retained_files.lock();
            if let Some((pages, _)) = retained.files.pop(&ino) {
                retained.total_pages -= pages;
            }
            retained.failed.insert(ino, (shared.clone(), pin));
        } else {
            self.retained_files.lock().failed.remove(&ino);
        }
        result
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

    pub(super) fn namespace_epoch(&self) -> usize {
        self.namespace_epoch.load(Ordering::Acquire)
    }

    pub(super) fn lock_for_namespace_update(&self) -> MutexGuard<'_, LwExt4Filesystem> {
        let fs = self.lock_for_update();
        self.namespace_epoch.fetch_add(1, Ordering::AcqRel);
        fs
    }

    pub(super) fn lock_for_create(
        &self,
        parent: u32,
        name: &str,
        absent_at: Option<usize>,
    ) -> (MutexGuard<'_, LwExt4Filesystem>, bool) {
        let fs = self.inner.lock();
        let previous = self.revision.fetch_add(1, Ordering::Release);
        let epoch = self.namespace_epoch.fetch_add(1, Ordering::AcqRel);
        if absent_at == Some(epoch) {
            return (fs, true);
        }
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
        let _io = self.retained_io.lock();
        for (ino, shared) in self.snapshot_retained() {
            self.flush_retained_shared(ino, &shared)?;
        }
        #[cfg(feature = "times")]
        loop {
            let pending = self.pending_closes.lock().iter().next()
                .map(|(&ino, shared)| (ino, shared.clone()));
            let Some((ino, shared)) = pending else { break };
            self.flush_retained_shared(ino, &shared)?;
        }
        self.lock().flush().map_err(into_vfs_err)
    }
}
