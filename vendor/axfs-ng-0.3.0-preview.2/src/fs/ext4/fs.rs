use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    cell::OnceCell,
    mem,
    num::NonZeroUsize,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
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

const EXT4_CONFIG: FsConfig = FsConfig { bcache_size: 4096 };

const PAGE_BYTES: usize = 4096;
// Bound inode metadata separately: empty and sub-page files can exhaust
// the inode slots well before the payload budget. Slots grow on demand.
const MAX_DELAYED_FILES: usize = 65536;
const ACTIVE_SWEEP_INTERVAL: usize = 8192;
const MAX_RETAINED_PAGES: usize = (128 << 20) / PAGE_BYTES;
const MAX_DELAYED_PAGES: usize = (448 << 20) / PAGE_BYTES;
const PAGE_RESERVE: usize = (192 << 20) / PAGE_BYTES;

struct InoMap<V> {
    slots: Vec<Option<(u32, V)>>,
    len: usize,
}

impl<V> Default for InoMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> InoMap<V> {
    #[inline]
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn hash(key: u32, mask: usize) -> usize {
        let h = key.wrapping_mul(0x9E37_79B1);
        ((h ^ (h >> 16)) as usize) & mask
    }

    fn grow(&mut self) {
        let new_cap = (self.slots.len() * 2).max(64);
        let mask = new_cap - 1;
        let mut new_slots: Vec<Option<(u32, V)>> = (0..new_cap).map(|_| None).collect();
        for entry in self.slots.drain(..).flatten() {
            let mut idx = Self::hash(entry.0, mask);
            while new_slots[idx].is_some() {
                idx = (idx + 1) & mask;
            }
            new_slots[idx] = Some(entry);
        }
        self.slots = new_slots;
    }

    #[inline]
    fn slot(&self, key: u32) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut idx = Self::hash(key, mask);
        while let Some((k, _)) = &self.slots[idx] {
            if *k == key {
                return Some(idx);
            }
            idx = (idx + 1) & mask;
        }
        None
    }

    fn get(&self, key: u32) -> Option<&V> {
        self.slots[self.slot(key)?].as_ref().map(|(_, v)| v)
    }

    fn get_mut(&mut self, key: u32) -> Option<&mut V> {
        let idx = self.slot(key)?;
        self.slots[idx].as_mut().map(|(_, v)| v)
    }

    fn insert(&mut self, key: u32, val: V) -> Option<V> {
        if self.slots.is_empty() || (self.len + 1) * 4 >= self.slots.len() * 3 {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut idx = Self::hash(key, mask);
        while let Some((k, v)) = &mut self.slots[idx] {
            if *k == key {
                return Some(mem::replace(v, val));
            }
            idx = (idx + 1) & mask;
        }
        self.slots[idx] = Some((key, val));
        self.len += 1;
        None
    }

    fn remove(&mut self, key: u32) -> Option<V> {
        self.remove_at(self.slot(key)?)
    }

    // Bucket positions are valid only until the next mutation.
    fn remove_at(&mut self, idx: usize) -> Option<V> {
        let mask = self.slots.len() - 1;
        let removed = self.slots[idx].take().map(|(_, v)| v);
        self.len -= 1;
        let mut hole = idx;
        let mut cur = (idx + 1) & mask;
        while let Some((k, _)) = self.slots[cur] {
            let ideal = Self::hash(k, mask);
            let dist_cur = cur.wrapping_sub(ideal) & mask;
            let dist_hole = hole.wrapping_sub(ideal) & mask;
            if dist_hole < dist_cur {
                self.slots[hole] = self.slots[cur].take();
                hole = cur;
            }
            cur = (cur + 1) & mask;
        }
        removed
    }

    fn retain(&mut self, keep: impl Fn(&V) -> bool) {
        // Start after an empty bucket so backward shifts during deletion
        // cannot move an unvisited entry into an already scanned cluster.
        let Some(empty) = self.slots.iter().position(Option::is_none) else { return };
        let mask = self.slots.len() - 1;
        let mut idx = (empty + 1) & mask;
        while idx != empty {
            if let Some((key, value)) = &self.slots[idx] && !keep(value) {
                let key = *key;
                self.remove(key);
                // A different entry may now occupy the same bucket.
                continue;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[cfg(feature = "times")]
    fn first(&self) -> Option<(u32, &V)> {
        if self.len == 0 {
            return None;
        }
        self.slots.iter().flatten().next().map(|(k, v)| (*k, v))
    }
}

#[derive(Default)]
struct BufferedFile {
    node: Weak<Inode>,
    cache: Weak<CachedFileShared>,
    retained: Option<Retention>,
}

// Inode numbers, not bucket addresses: growth and backward-shift deletion
// relocate entries. Zero is not a valid ext4 or delayed inode number.
struct Retention {
    shared: Arc<CachedFileShared>,
    pages: usize,
    older: u32,
    newer: u32,
}

// Only ENOENT observations made under the filesystem lock are remembered.
// A miss and a VFS directory snapshot use the same parent generation.
struct MissingName {
    epoch: usize,
    parent: u32,
    len: usize,
    name: [u8; 255],
}

pub struct Ext4Filesystem {
    missing_name: Mutex<MissingName>,
    inner: Mutex<LwExt4Filesystem>,
    root_dir: OnceCell<DirEntry>,
    // Alias-safe directory versions without a heap allocation per directory.
    // A stripe collision only invalidates an unrelated negative proof.
    namespace_epochs: [AtomicUsize; 256],
    // One recently mapped file per mount, at most 256 additional 4 KiB frames.
    closed_mapping: Mutex<Option<(u32, Arc<crate::highlevel::ClosedMapping>)>>,
    closed_mapping_ino: AtomicU32,
    metadata_cache: Mutex<lru::LruCache<u32, Metadata>>,
    // Up to 256 inodes known to be absent from the metadata LRU (zero means none).
    // Both publishers and invalidators hold inner. Cache readers can change
    // recency and overlay timestamps, but cannot add entries.
    metadata_absent: [AtomicU32; 256],
    // One index for active and retained files. Never take the page
    // lock or perform writeback while holding this spinlock.
    retained_files: Mutex<RetainedCache>,
    // Serializes detached writeback with last unlink and inode-number reuse.
    pub(super) retained_io: axsync::Mutex<()>,
    #[cfg(feature = "times")]
    pending_closes: Mutex<InoMap<Arc<CachedFileShared>>>,
    #[cfg(feature = "times")]
    pending_closes_len: AtomicUsize,
}

struct RetainedCache {
    files: InoMap<BufferedFile>,
    oldest: u32,
    newest: u32,
    retained_count: usize,
    sweep_at: usize,
    total_pages: usize,
    file_limit: usize,
    page_limit: usize,
    // On an I/O error keep both the dirty cache and its inode alive for retry.
    failed: BTreeMap<u32, (Arc<CachedFileShared>, Arc<()>)>,
}

impl RetainedCache {
    fn new(file_limit: usize, page_limit: usize) -> Self {
        Self {
            files: InoMap::new(),
            oldest: 0,
            newest: 0,
            retained_count: 0,
            sweep_at: ACTIVE_SWEEP_INTERVAL,
            file_limit,
            page_limit,
            total_pages: 0,
            failed: BTreeMap::new(),
        }
    }

    fn link_mut(&mut self, ino: u32) -> &mut Retention {
        self.files.get_mut(ino).and_then(|file| file.retained.as_mut())
            .expect("missing retained inode")
    }

    fn unlink_neighbors(&mut self, older: u32, newer: u32) {
        if older == 0 {
            self.oldest = newer;
        } else {
            self.link_mut(older).newer = newer;
        }
        if newer == 0 {
            self.newest = older;
        } else {
            self.link_mut(newer).older = older;
        }
    }

    fn promote(&mut self, ino: u32) {
        if ino == self.newest {
            return;
        }
        let newest = self.newest;
        let entry = self.link_mut(ino);
        let older = mem::replace(&mut entry.older, newest);
        let newer = mem::replace(&mut entry.newer, 0);
        self.unlink_neighbors(older, newer);
        self.link_mut(newest).newer = ino;
        self.newest = ino;
    }

    // The caller may already have removed the inode's slot on last unlink.
    fn unlink(&mut self, entry: Retention) -> Arc<CachedFileShared> {
        self.unlink_neighbors(entry.older, entry.newer);
        self.total_pages -= entry.pages;
        self.retained_count -= 1;
        entry.shared
    }

    fn detach(&mut self, ino: u32) -> Option<Arc<CachedFileShared>> {
        let file = self.files.get_mut(ino)?;
        let entry = file.retained.take()?;
        // A delayed cache may still be opened during detached writeback.
        // Preserve its weak identity until all users have released it.
        if file.cache.strong_count() == 0 {
            self.files.remove(ino);
        }
        Some(self.unlink(entry))
    }

    fn append(&mut self, ino: u32, pages: usize) {
        debug_assert_ne!(ino, 0);
        if self.newest == 0 {
            self.oldest = ino;
        } else {
            self.link_mut(self.newest).newer = ino;
        }
        self.newest = ino;
        self.retained_count += 1;
        self.total_pages += pages;
    }

    fn reopen(&mut self, ino: u32) -> Option<Arc<CachedFileShared>> {
        let Some(entry) = self.files.get_mut(ino).and_then(|file| file.retained.as_mut()) else {
            return self.failed.get(&ino).map(|(shared, _)| shared.clone());
        };
        let shared = entry.shared.clone();
        self.promote(ino);
        Some(shared)
    }

    // Both close paths use the same charge and eviction rules. The drop path
    // already checked ownership before passing a reference to the cache.
    fn retain(
        &mut self, ino: u32, shared: &Arc<CachedFileShared>, pages: usize, check_owner: bool,
    ) -> Option<Vec<(u32, Arc<CachedFileShared>)>> {
        if let Some((failed, _)) = self.failed.get(&ino) {
            return (!check_owner || Arc::ptr_eq(failed, shared)).then(Vec::new);
        }
        let pages = pages.max(1);
        let mut slot = self.files.get_mut(ino);
        let old = slot.as_deref_mut().and_then(|file| file.retained.as_mut());
        if check_owner && old.as_ref().map_or_else(
            || Arc::strong_count(shared) != 1,
            |entry| !Arc::ptr_eq(&entry.shared, shared),
        ) {
            return None;
        }
        let previous = old.as_ref().map_or(0, |entry| entry.pages);
        if pages > 4 && self.total_pages - previous + pages > self.page_limit {
            // One large close must not displace a working set of small files.
            let cache = self.detach(ino).filter(|c| Arc::ptr_eq(c, shared))
                .unwrap_or_else(|| shared.clone());
            return Some(alloc::vec![(ino, cache)]);
        }
        if let Some(entry) = old {
            if !Arc::ptr_eq(&entry.shared, shared) {
                entry.shared = shared.clone();
            }
            self.total_pages = self.total_pages - entry.pages + pages;
            entry.pages = pages;
            self.promote(ino);
        } else {
            let entry = Retention { shared: shared.clone(), pages, older: self.newest, newer: 0 };
            if let Some(file) = slot {
                file.retained = Some(entry);
            } else {
                self.files.insert(ino, BufferedFile { retained: Some(entry), ..Default::default() });
            }
            self.append(ino, pages);
        }
        let mut evicted = Vec::new();
        while self.retained_count > self.file_limit || self.total_pages > self.page_limit {
            let id = self.oldest;
            let cache = self.detach(id).expect("missing LRU head");
            #[cfg(feature = "profile")]
            crate::profile::RETAINED_LRU_EVICTIONS.fetch_add(1, Ordering::Relaxed);
            evicted.push((id, cache));
        }
        Some(evicted)
    }
}

impl Ext4Filesystem {
    pub(super) fn active_cache(&self, id: u32, node: &Arc<Inode>) -> Arc<CachedFileShared> {
        let mut state = self.retained_files.lock();
        if let Some(file) = state.files.get_mut(id) {
            if let Some(shared) = file.cache.upgrade() {
                if file.node.strong_count() == 0 {
                    file.node = Arc::downgrade(node);
                }
                if file.retained.is_some() {
                    state.promote(id);
                }
                return shared;
            }
            let cache = Arc::new(CachedFileShared::new_delayed(node.take_initial_empty()));
            file.node = Arc::downgrade(node);
            file.cache = Arc::downgrade(&cache);
            return cache;
        }
        // A retained slot cannot be reclaimed by a weak-reference sweep.
        // Large batches of closed files must not trigger full-table scans.
        if state.files.len() - state.retained_count >= state.sweep_at {
            state.files.retain(|file| {
                file.retained.is_some() || file.cache.strong_count() != 0
            });
            state.sweep_at = state.files.len() - state.retained_count + ACTIVE_SWEEP_INTERVAL;
        }
        let cache = Arc::new(CachedFileShared::new_delayed(node.take_initial_empty()));
        state.files.insert(id, BufferedFile {
            node: Arc::downgrade(node),
            cache: Arc::downgrade(&cache),
            retained: None,
        });
        cache
    }

    pub fn new(dev: AxBlockDevice) -> VfsResult<Filesystem> {
        // Small machines split half the free pages between retained caches
        // and delayed inodes. On larger machines only the latter may grow
        // beyond 128 MiB: detached frames are charged a full page apiece.
        // Leave at least 192 MiB outside both budgets when growing them.
        let free_pages = axalloc::global_allocator().available_pages();
        let page_limit = (free_pages / 4).clamp(1, MAX_RETAINED_PAGES);
        let delayed_pages = free_pages
            .saturating_sub(page_limit + PAGE_RESERVE)
            .clamp(page_limit, MAX_DELAYED_PAGES);
        let file_limit = (free_pages / 2).clamp(1, MAX_DELAYED_FILES);
        let ext4 = lwext4_rust::Ext4Filesystem::new_with_delayed_limits(
            Ext4Disk::new(dev), EXT4_CONFIG, file_limit, delayed_pages * PAGE_BYTES,
        ).map_err(into_vfs_err)?;
        #[cfg(feature = "profile")]
        {
            crate::profile::LAST_MOUNT_PAGE_LIMIT.store(page_limit as u64, Ordering::Relaxed);
            crate::profile::LAST_MOUNT_FILE_LIMIT.store(file_limit as u64, Ordering::Relaxed);
        }
        let fs = Arc::new(Self {
            inner: Mutex::new(ext4),
            missing_name: Mutex::new(MissingName {
                epoch: 0,
                parent: 0,
                len: 0,
                name: [0; 255],
            }),
            root_dir: OnceCell::new(),
            namespace_epochs: [const { AtomicUsize::new(0) }; 256],
            closed_mapping: Mutex::new(None),
            closed_mapping_ino: AtomicU32::new(0),
            metadata_cache: Mutex::new(lru::LruCache::new(NonZeroUsize::new(256).unwrap())),
            metadata_absent: [const { AtomicU32::new(0) }; 256],
            retained_files: Mutex::new(RetainedCache::new(file_limit, page_limit)),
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

    #[inline]
    pub(super) fn try_lock(&self) -> Option<MutexGuard<'_, LwExt4Filesystem>> {
        self.inner.try_lock()
    }

    /// Data and attribute mutations do not change the directory namespace.
    #[inline]
    pub(crate) fn lock_for_update(&self) -> MutexGuard<'_, LwExt4Filesystem> {
        self.inner.lock()
    }

    // The caller holds inner, so consecutive edits of the same directory
    // can reuse a previous eviction until the next metadata publication.
    #[inline(always)]
    fn is_metadata_absent(&self, ino: u32) -> bool {
        ino != 0 && self.metadata_absent[(ino as usize) & 255].load(Ordering::Relaxed) == ino
    }

    #[inline(always)]
    fn mark_metadata_absent(&self, ino: u32) {
        if ino != 0 {
            self.metadata_absent[(ino as usize) & 255].store(ino, Ordering::Relaxed);
        }
    }

    #[inline(always)]
    fn clear_metadata_absent(&self, ino: u32) {
        let slot = &self.metadata_absent[(ino as usize) & 255];
        if slot.load(Ordering::Relaxed) == ino {
            slot.store(0, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(super) fn invalidate_metadata_inode(&self, ino: u32) {
        if self.is_metadata_absent(ino) {
            return;
        }
        self.metadata_cache.lock().pop(&ino);
        self.mark_metadata_absent(ino);
    }

    pub(super) fn invalidate_metadata_pair(&self, a: u32, b: u32) {
        let mut cache = self.metadata_cache.lock();
        cache.pop(&a);
        cache.pop(&b);
        self.mark_metadata_absent(a);
        self.mark_metadata_absent(b);
    }

    // All LRU insertions, including inode reuse, revoke a matching absence.
    fn publish_metadata(&self, cache: &mut lru::LruCache<u32, Metadata>, ino: u32, metadata: Metadata) {
        self.clear_metadata_absent(ino);
        cache.put(ino, metadata);
    }

    pub(super) fn replace_metadata_inodes(&self, invalidate: u32, ino: u32, metadata: Metadata) {
        let mut cache = self.metadata_cache.lock();
        cache.pop(&invalidate);
        self.mark_metadata_absent(invalidate);
        self.publish_metadata(&mut cache, ino, metadata);
    }

    pub(super) fn invalidate_all_metadata(&self) {
        if let Some(mut cache) = self.metadata_cache.try_lock() {
            cache.clear();
        }
    }

    pub(super) fn has_other_cache_owner(&self, shared: &Arc<CachedFileShared>) -> bool {
        let _state = self.retained_files.lock();
        Arc::strong_count(shared) > 1
    }

    // Only called after the last link and all open/mapped pins are gone.
    pub(super) fn forget_unlinked(&self, ino: u32) -> Option<Arc<CachedFileShared>> {
        let mut state = self.retained_files.lock();
        let file = state.files.remove(ino)?;
        file.retained.map(|entry| state.unlink(entry))
    }

    pub(crate) fn get_retained(&self, ino: u32) -> Option<Arc<CachedFileShared>> {
        self.retained_files.lock().reopen(ino)
    }

    pub(crate) fn retain_shared(
        &self, ino: u32, shared: &Arc<CachedFileShared>,
    ) -> Vec<(u32, Arc<CachedFileShared>)> {
        let pages = shared.page_count();
        self.retained_files.lock().retain(ino, shared, pages, false).unwrap_or_default()
    }

    #[cfg(feature = "times")]
    pub(super) fn try_retain_on_close(
        &self, ino: u32, shared: &Arc<CachedFileShared>, pages: usize,
    ) -> Option<Vec<(u32, Arc<CachedFileShared>)>> {
        self.retained_files.lock().retain(ino, shared, pages, true)
    }

    pub(crate) fn pop_retained(&self, ino: u32) -> Option<Arc<CachedFileShared>> {
        let mut state = self.retained_files.lock();
        state.detach(ino).or_else(|| state.failed.get(&ino).map(|(shared, _)| shared.clone()))
    }

    pub(crate) fn snapshot_retained(&self) -> Vec<(u32, Arc<CachedFileShared>)> {
        let state = self.retained_files.lock();
        let mut out = Vec::with_capacity(state.retained_count + state.failed.len());
        let mut ino = state.newest;
        for _ in 0..state.retained_count {
            let entry = state.files.get(ino).and_then(|file| file.retained.as_ref())
                .expect("missing retained inode");
            out.push((ino, entry.shared.clone()));
            ino = entry.older;
        }
        debug_assert_eq!(ino, 0);
        out.extend(state.failed.iter().map(|(&ino, (shared, _))| (ino, shared.clone())));
        out
    }

    // Lock order: retained_io -> page map -> filesystem -> registry.
    // A racing open either owns the original cache (so we decline), or
    // creates a new cache backed by the pages published under this lock.
    #[cfg(feature = "times")]
    pub(crate) fn stage_closed(
        &self, ino: u32, shared: &Arc<CachedFileShared>, len: usize,
        atime: Option<core::time::Duration>, mtime: core::time::Duration,
        take: impl FnOnce() -> crate::highlevel::DetachedPages,
    ) -> bool {
        let mut fs = self.lock();
        let staged = fs.try_stage_closed(ino, len, atime, mtime, || {
            let mut state = self.retained_files.lock();
            let slot = state.files.slot(ino)?;
            let (_, file) = state.files.slots[slot].as_ref()?;
            // Retained and failed writeback caches hold their own strong
            // references. Never retire a shared or replaced cache.
            if file.cache.as_ptr() != Arc::as_ptr(shared) || Arc::strong_count(shared) != 1
                || file.retained.is_some()
            {
                return None;
            }
            state.files.remove_at(slot);
            Some(take())
        });
        if staged {
            self.invalidate_metadata_inode(ino);
            self.invalidate_pages(ino);
        }
        staged
    }

    pub(crate) fn stage_pages(
        &self, ino: u32, len: usize, take: impl FnOnce() -> crate::highlevel::DetachedPages,
    ) -> bool {
        let mut fs = self.lock_for_update();
        if !fs.try_stage_pages(ino, len, take) {
            return false;
        }
        self.invalidate_metadata_inode(ino);
        self.invalidate_pages(ino);
        true
    }

    pub(crate) fn write_bytes_on_close(&self, ino: u32, data: &[u8], offset: u64) -> VfsResult<usize> {
        let mut fs = self.lock_for_update();
        self.invalidate_metadata_inode(ino);
        self.invalidate_pages(ino);
        fs.write_on_close(ino, data, offset).map_err(into_vfs_err)
    }

    #[inline(always)]
    pub(super) fn try_fill_staged<const NEW_PAGE: bool>(
        &self, ino: u32, old: u64, end: u64, fill: impl FnOnce() -> bool,
    ) -> bool {
        let Some(mut fs) = self.try_lock() else { return false };
        // Leave any required cache eviction to the ordinary growth path.
        if !self.is_metadata_absent(ino)
            || self.closed_mapping_ino.load(Ordering::Acquire) == ino
        {
            return false;
        }
        if NEW_PAGE {
            fs.try_fill_staged_page(ino, old, end, fill)
        } else {
            fs.try_fill_reserved_tail(ino, old, end, fill)
        }
    }

    #[inline(always)]
    pub(super) fn can_grow_staged(&self, ino: u32, old: u64, window_end: u64) -> bool {
        let Some(mut fs) = self.try_lock() else { return false };
        if !self.is_metadata_absent(ino)
            || self.closed_mapping_ino.load(Ordering::Acquire) == ino
        {
            return false;
        }
        fs.can_grow_staged(ino, old, window_end)
    }

    #[inline(always)]
    pub(super) fn commit_staged_window(&self, ino: u32, old: u64, end: u64) -> bool {
        let Some(mut fs) = self.try_lock() else { return false };
        if !self.is_metadata_absent(ino)
            || self.closed_mapping_ino.load(Ordering::Acquire) == ino
        {
            return false;
        }
        fs.commit_staged_window(ino, old, end)
    }

    pub(crate) fn ensure_len_raw(&self, ino: u32, end: u64) -> VfsResult<()> {
        let mut fs = self.lock();
        fs.ensure_len(ino, end, || {
            self.invalidate_metadata_inode(ino);
            self.invalidate_pages(ino);
        })
        .map_err(into_vfs_err)
    }

    #[cfg(feature = "times")]
    pub(super) fn defer_times(&self, ino: u32, shared: &Arc<CachedFileShared>,
                              atime: Option<core::time::Duration>, mtime: core::time::Duration) {
        let mut pending = self.pending_closes.lock();
        let previous_atime = pending.get(ino).and_then(|old| old.close_times.lock().0);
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
        if pending.remove(ino).is_some() {
            self.pending_closes_len
                .store(pending.len(), Ordering::Release);
        }
    }

    #[cfg(feature = "times")]
    pub(super) fn overlay_times(&self, ino: u32, meta: &mut Metadata) {
        if self.pending_closes_len.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(shared) = self.pending_closes.lock().get(ino) {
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
        let pending = self.pending_closes.lock().get(ino).cloned();
        if let Some(shared) = pending {
            let (atime, mtime) = *shared.close_times.lock();
            fs.write_close_times(ino, atime, mtime).map_err(into_vfs_err)?;
            self.invalidate_metadata_inode(ino);
            let mut map = self.pending_closes.lock();
            if map.remove(ino).is_some() {
                self.pending_closes_len.store(map.len(), Ordering::Release);
            }
        }
        Ok(())
    }

    pub(super) fn finish_file_sync(&self, ino: u32) -> VfsResult<()> {
        // Preserve the mount's retry path for a previously failed writeback.
        if self.retained_files.lock().failed.contains_key(&ino) {
            return self.flush();
        }
        self.lock().flush_device_cache().map_err(into_vfs_err)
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
            retained.detach(ino);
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
            miss.epoch = self.namespace_epoch(parent).load(Ordering::Relaxed);
        }
    }

    #[inline]
    pub(super) fn namespace_epoch(&self, dir: u32) -> &AtomicUsize {
        &self.namespace_epochs[dir as usize % self.namespace_epochs.len()]
    }

    // Every writer holds inner, including rename and directory inode reuse.
    // Readers outside the lock use Acquire to validate their VFS snapshot.
    #[inline(always)]
    pub(super) fn bump_namespace_epoch(&self, parent: u32) -> usize {
        let stripe = self.namespace_epoch(parent);
        let previous = stripe.load(Ordering::Relaxed);
        stripe.store(previous.wrapping_add(1), Ordering::Relaxed);
        previous
    }

    // Only commit a successful staged unlink. Pass the actual previous
    // generation back to the VFS rather than sampling it before locking.
    #[inline]
    pub(super) fn note_unlink(&self, parent: u32) -> usize {
        let previous = self.bump_namespace_epoch(parent);
        self.invalidate_metadata_inode(parent);
        previous
    }

    #[inline(always)]
    pub(super) fn advance_namespace_epoch(&self, parent: u32, delta: usize) {
        let stripe = self.namespace_epoch(parent);
        let previous = stripe.load(Ordering::Relaxed);
        stripe.store(previous.wrapping_add(delta), Ordering::Relaxed);
    }

    /// Borrow `&mut LwExt4Filesystem` directly for a pinned UP IRQ-off unlink burst.
    #[inline(always)]
    pub(super) unsafe fn try_borrow_burst_fs(
        &self,
        parent_ino: u32,
    ) -> Option<(usize, &mut LwExt4Filesystem)> {
        if self.inner.is_locked()
            || !self.is_metadata_absent(parent_ino)
        {
            return None;
        }
        let epoch = self.namespace_epoch(parent_ino).load(Ordering::Relaxed);
        Some((epoch, unsafe { &mut *self.inner.as_mut_ptr() }))
    }

    #[inline(always)]
    pub(super) unsafe fn try_append_ephemeral_zeroes_irq_off(
        &self, id: u32, offset: usize, len: usize,
    ) -> bool {
        if self.inner.is_locked() {
            return false;
        }
        unsafe { &mut *self.inner.as_mut_ptr() }.try_append_ephemeral_zeroes(id, offset, len)
    }

    #[inline(always)]
    pub(super) fn try_unlink_ephemeral_direct(
        &self,
        parent_ino: u32,
        key: axfs_ng_vfs::NameKey<'_>,
    ) -> Option<usize> {
        if self.inner.is_locked()
            || !self.is_metadata_absent(parent_ino)
        {
            return None;
        }
        // SAFETY: only called from UP IRQ-off `try_unlink_ephemeral_with`
        // while `self.inner` is unlocked; `try_retire_private_zero` cannot
        // block, drop external locks, or reenter the filesystem.
        let fs = unsafe { &mut *self.inner.as_mut_ptr() };
        if fs.try_retire_private_zero(parent_ino, key).is_some() {
            return Some(self.bump_namespace_epoch(parent_ino));
        }
        let fs = self.try_lock_uncached_parent(parent_ino)?;
        self.retire_with_storage(fs, parent_ino, key)
    }

    #[inline(always)]
    pub(super) fn try_create_ephemeral_direct_unlocked(
        &self,
        parent_ino: u32,
        name: &axfs_ng_vfs::FileName,
        mode: u32,
        gid: u32,
        epoch: usize,
        generation: &'static core::sync::atomic::AtomicU64,
    ) -> Option<u32> {
        if self.inner.is_locked()
            || !self.is_metadata_absent(parent_ino)
            || self.namespace_epoch(parent_ino).load(Ordering::Relaxed) != epoch
        {
            return None;
        }
        // SAFETY: only called from UP IRQ-off `try_create_ephemeral_with`
        // while `self.inner` is unlocked; `try_defer_ephemeral` is bounded
        // and nonblocking.
        let fs = unsafe { &mut *self.inner.as_mut_ptr() };
        let id = fs.try_defer_ephemeral(parent_ino, name, mode, gid, generation)?;
        self.bump_namespace_epoch(parent_ino);
        Some(id)
    }

    #[inline(never)]
    fn retire_with_storage(
        &self,
        mut fs: MutexGuard<'_, LwExt4Filesystem>,
        parent_ino: u32,
        key: axfs_ng_vfs::NameKey<'_>,
    ) -> Option<usize> {
        let mut release = crate::highlevel::Release::default();
        if !fs.retire_ephemeral(parent_ino, key, |batch, data, last| {
            release.retire(batch, data, last);
        }) {
            return None;
        }
        let previous = self.bump_namespace_epoch(parent_ino);
        drop(fs);
        Some(previous)
    }

    // The IRQ-off caller already holds the directory cache. Keep a single
    // name lookup and the same owner transfer for zero and nonzero payloads.
    // The try-lock variant also proves that parent eviction is unnecessary.
    #[inline(always)]
    pub(super) fn unlink_ephemeral_into<const TRY_ONLY: bool>(
        &self,
        parent_ino: u32,
        edit: &mut axfs_ng_vfs::StagedUnlink<'_, '_>,
    ) {
        let mut fs = if TRY_ONLY {
            let Some(guard) = self.try_lock_uncached_parent(parent_ino) else { return };
            guard
        } else {
            self.inner.lock()
        };
        let mut release = crate::highlevel::Release::default();
        if !fs.retire_ephemeral(parent_ino, edit.key(), |batch, data, last| {
            release.retire(batch, data, last);
        }) {
            return;
        }
        let previous = if TRY_ONLY {
            self.bump_namespace_epoch(parent_ino)
        } else {
            self.note_unlink(parent_ino)
        };
        drop(fs);
        edit.commit(previous);
    }

    pub(super) fn lock_for_namespace_update(
        &self, parent: u32, destination: Option<u32>,
    ) -> MutexGuard<'_, LwExt4Filesystem> {
        let fs = self.inner.lock();
        self.bump_namespace_epoch(parent);
        if let Some(dst) = destination
            && !core::ptr::eq(self.namespace_epoch(parent), self.namespace_epoch(dst))
        {
            self.bump_namespace_epoch(dst);
        }
        fs
    }

    #[inline]
    pub(super) fn try_lock_uncached_parent(
        &self, parent: u32,
    ) -> Option<MutexGuard<'_, LwExt4Filesystem>> {
        let fs = self.inner.try_lock()?;
        // Eviction could block or free a cache entry. Require a previous
        // eviction that is still valid under the same filesystem lock.
        self.is_metadata_absent(parent)
            .then_some(fs)
    }

    #[inline]
    pub(super) fn try_lock_for_create(
        &self, parent: u32, epoch: usize,
    ) -> Option<MutexGuard<'_, LwExt4Filesystem>> {
        let fs = self.try_lock_uncached_parent(parent)?;
        (self.namespace_epoch(parent).load(Ordering::Relaxed) == epoch).then_some(fs)
    }

    pub(super) fn lock_for_create(
        &self,
        parent: u32,
        name: &str,
        absent_at: Option<usize>,
    ) -> (MutexGuard<'_, LwExt4Filesystem>, bool) {
        let fs = self.inner.lock();
        let epoch = self.bump_namespace_epoch(parent);
        if absent_at == Some(epoch) {
            return (fs, true);
        }
        let miss = self.missing_name.lock();
        let absent = miss.epoch == epoch
            && miss.parent == parent
            && &miss.name[..miss.len] == name.as_bytes();
        (fs, absent)
    }

    // CachedFile owns clean frames, including across reopen via RetainedCache.
    // Only detached read-only mappings need separate invalidation.
    pub(super) fn mapping_slot(&self, ino: u32) -> Arc<crate::highlevel::ClosedMapping> {
        let mut current = self.closed_mapping.lock();
        if let Some((owner, slot)) = &*current && *owner == ino {
            return slot.clone();
        }
        let slot = Arc::new(crate::highlevel::ClosedMapping::new(None));
        *current = Some((ino, slot.clone()));
        self.closed_mapping_ino.store(ino, Ordering::Release);
        slot
    }

    // Called under the filesystem lock, also on paths that may partially fail.
    pub(super) fn invalidate_pages(&self, ino: u32) {
        if self.closed_mapping_ino.load(Ordering::Acquire) == ino {
            let mut current = self.closed_mapping.lock();
            if current.as_ref().is_some_and(|(owner, _)| *owner == ino) {
                current.take();
                self.closed_mapping_ino.store(0, Ordering::Release);
            }
        }
    }

    // A failed unlink or rename can already have reclaimed a destination inode.
    // Drop clean copies before the operation without doing an extra directory lookup.
    pub(super) fn invalidate_namespace_pages(&self) {
        self.closed_mapping.lock().take();
        self.closed_mapping_ino.store(0, Ordering::Release);
    }

    /// Cached by inode number so metadata survives transient pathname lookups.
    /// Cache hits can bypass the filesystem lock. A contended cache is a miss.
    pub(crate) fn cached_metadata(&self, ino: u32) -> Option<Metadata> {
        // Use `peek` so read-only fstat/statx calls do not mutate the LRU list.
        self.metadata_cache.try_lock()?.peek(&ino).cloned()
    }

    pub(crate) fn cache_metadata(&self, ino: u32, metadata: &Metadata) {
        // The caller still holds the filesystem lock. Never wait on a cache
        // reader that may have been preempted on this CPU.
        if let Some(mut cache) = self.metadata_cache.try_lock() {
            self.publish_metadata(&mut cache, ino, metadata.clone());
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
        crate::highlevel::drain_staged_storage();
        let _io = self.retained_io.lock();
        let active: Vec<_> = {
            // retained_io stabilizes the retained set until both passes finish.
            // Reopened files can belong to both sets. Flush them only once,
            // via the retained pass, including any failed writeback pin.
            let retained = self.retained_files.lock();
            let files = &retained.files;
            if files.len() == 0 {
                Vec::new()
            } else {
                files.slots.iter().flatten()
                    .filter_map(|(id, file)| {
                        let ptr = file.cache.as_ptr();
                        if file.retained.as_ref().is_some_and(|entry| Arc::as_ptr(&entry.shared) == ptr)
                            || retained.failed.get(id).is_some_and(|(c, _)| Arc::as_ptr(c) == ptr)
                        {
                            return None;
                        }
                        Some((*id, file.node.upgrade()?, file.cache.upgrade()?))
                    })
                    .collect()
            }
        };
        for (id,_pin,cache) in active { self.flush_retained_shared(id,&cache)?; }
        for (ino, shared) in self.snapshot_retained() {
            self.flush_retained_shared(ino, &shared)?;
        }
        #[cfg(feature = "times")]
        loop {
            let pending = self.pending_closes.lock().first()
                .map(|(ino, shared)| (ino, shared.clone()));
            let Some((ino, shared)) = pending else { break };
            self.flush_retained_shared(ino, &shared)?;
        }
        self.lock().flush().map_err(into_vfs_err)
    }
}
