use alloc::{borrow::ToOwned, string::String, sync::Arc};
use core::{
    mem,
    ops::{Deref, DerefMut},
};

use hashbrown::{HashTable, hash_table::Entry};

use super::{DirEntry, FileName, NameKey};
use crate::{
    MetadataUpdate, Mutex, MutexGuard, NodeOps, NodePermission, NodeType, VfsError, VfsResult,
    path::{DOT, DOTDOT, MAX_NAME_LEN, verify_entry_name},
};

/// A trait for a sink that can receive directory entries.
pub trait DirEntrySink {
    /// Accept a directory entry, returns `false` if the sink is full.
    ///
    /// `offset` is the offset of the next entry to be read.
    ///
    /// It's not recommended to operate on the node inside the `accept`
    /// function, since some filesystem may impose a lock while iterating the
    /// directory, and operating on the node may cause deadlock.
    fn accept(&mut self, name: &str, ino: u64, node_type: NodeType, offset: u64) -> bool;
}

impl<F: FnMut(&str, u64, NodeType, u64) -> bool> DirEntrySink for F {
    fn accept(&mut self, name: &str, ino: u64, node_type: NodeType, offset: u64) -> bool {
        self(name, ino, node_type, offset)
    }
}

#[derive(Default)]
struct DirChildren {
    entries: HashTable<(FileName, DirEntry)>,
    // A bucket number is only a hint. It never pins a name or dentry.
    recent_bucket: usize,
    complete_at: Option<usize>,
    // At complete_at, count names added since the scan which are in
    // neither listed nor entries. Publication to disk alone does not make
    // a name visible in either set. An epoch mismatch invalidates the proof.
    backend_only: usize,
    // readdir supplies names, but does not materialize their dentries.
    // Keyed by NameKey::hash() so try_create_ephemeral reuses the hash.
    listed: HashTable<String>,
    scan: Option<DirectoryScan>,
}

struct DirectoryScan {
    epoch: usize,
    next: u64,
    names: HashTable<String>,
}

enum DirCacheRef<'a> {
    Guard(MutexGuard<'a, DirChildren>),
    Local(&'a mut DirChildren),
}

impl Deref for DirCacheRef<'_> {
    type Target = DirChildren;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Guard(g) => g,
            Self::Local(r) => r,
        }
    }
}

impl DerefMut for DirCacheRef<'_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Guard(g) => g,
            Self::Local(r) => r,
        }
    }
}

/// A staged name can be removed only while the directory still owns the
/// cache miss. The backend consumes the guard on success. A rejected probe
/// leaves it held for the ordinary lookup, including mount and pin checks.
pub struct StagedUnlink<'dir, 'name> {
    children: Option<DirCacheRef<'dir>>,
    key: NameKey<'name>,
}

impl<'name> StagedUnlink<'_, 'name> {
    #[inline]
    pub fn key(&self) -> NameKey<'name> {
        self.key
    }

    /// Publish the completed namespace edit and release the directory
    /// before the backend disposes of the detached contents.
    #[inline]
    pub fn commit(&mut self, previous: usize) {
        let mut children = self.children.take().expect("duplicate unlink commit");
        // Ephemeral creates already verified absence from `listed`; only
        // `complete_at` and `backend_only` need updating here.
        if children.complete_at == Some(previous) {
            children.backend_only -= 1;
            children.complete_at = Some(previous.wrapping_add(1));
        } else {
            children.complete_at = None;
        }
    }
}

impl DirChildren {
    fn get(&self, key: NameKey<'_>) -> Option<&DirEntry> {
        if self.entries.is_empty() { return None; }
        self.entries.find(key.hash(), |(n, _)| n.matches(key)).map(|(_, node)| node)
    }

    #[inline(never)]
    fn find_bucket(&self, key: NameKey<'_>) -> Option<usize> {
        self.entries.find_bucket_index(key.hash(), |(name, _)| name.matches(key))
    }

    #[inline]
    fn lookup_cached(&mut self, key: NameKey<'_>) -> Option<&DirEntry> {
        // Keep the same directory lock throughout. Resizes and namespace edits
        // can invalidate any index, so check occupancy and the full name again.
        if let Some((name, node)) = self.entries.get_bucket(self.recent_bucket)
            && name.matches(key)
        {
            return Some(node);
        }
        self.recent_bucket = self.find_bucket(key)?;
        self.entries.get_bucket(self.recent_bucket).map(|(_, node)| node)
    }

    fn remove(&mut self, key: NameKey<'_>) -> Option<(FileName, DirEntry)> {
        if self.entries.is_empty() { return None; }
        let slot = self.entries.find_entry(key.hash(), |(n, _)| n.matches(key)).ok()?;
        Some(slot.remove().0)
    }

    fn insert(&mut self, name: FileName, node: DirEntry) -> Option<DirEntry> {
        match self.entries.entry(name.hash(), |(n, _)| n.matches(name.key()), |(n, _)| n.hash()) {
            Entry::Occupied(mut slot) => Some(mem::replace(&mut slot.get_mut().1, node)),
            Entry::Vacant(slot) => {
                slot.insert((name, node));
                None
            }
        }
    }


    fn absent_at(&self, name: &str, epoch: Option<usize>) -> bool {
        self.backend_only == 0 && self.absent_from_snapshot(name, epoch)
    }

    fn absent_from_snapshot(&self, name: &str, epoch: Option<usize>) -> bool {
        self.absent_from_snapshot_key(NameKey::new(name), epoch)
    }

    #[inline(always)]
    fn absent_from_snapshot_key(&self, key: NameKey<'_>, epoch: Option<usize>) -> bool {
        let name = key.text();
        epoch.is_some()
            && self.complete_at == epoch
            && name != DOT
            && name != DOTDOT
            && (self.listed.is_empty()
                || self.listed.find(key.hash(), |s| s == name).is_none())
    }

    // Only after a successful backend lookup on a cache miss, or removal
    // of an uncached name. A later unlink of the dentry must not count twice.
    fn accounted(&mut self, name: &str, epoch: Option<usize>) {
        if self.backend_only != 0 && self.absent_from_snapshot(name, epoch) {
            self.backend_only -= 1;
        }
    }

    #[inline(always)]
    fn advance(&mut self, previous: Option<usize>) {
        if self.complete_at == previous {
            self.complete_at = previous.map(|v| v.wrapping_add(1));
        }
    }
}

pub trait DirNodeOps: NodeOps {
    /// Reads directory entries.
    ///
    /// Returns the number of entries read.
    ///
    /// Implementations should ensure that `.` and `..` are present in the
    /// result.
    fn read_dir(&self, offset: u64, sink: &mut dyn DirEntrySink) -> VfsResult<usize>;

    /// Lookups a directory entry by name.
    fn lookup(&self, name: &str) -> VfsResult<DirEntry>;

    /// Reuse the component digest when the backend has a name index.
    fn lookup_key(&self, key: NameKey<'_>) -> VfsResult<DirEntry> {
        self.lookup(key.text())
    }

    /// Returns whether directory entries can be cached.
    ///
    /// Some filesystems (like '/proc') may not support caching directory
    /// entries, as they may change frequently or not be backed by persistent
    /// storage.
    ///
    /// If this returns `false`, the directory will not be cached in dentry and
    /// each call to [`DirNode::lookup`] will end up calling [`lookup`].
    /// Implementations should take care to handle cases where [`lookup`] is
    /// called multiple times for the same name.
    fn is_cacheable(&self) -> bool {
        true
    }

    /// Creates a directory entry.
    fn create(
        &self,
        name: &str,
        node_type: NodeType,
        permission: NodePermission,
    ) -> VfsResult<DirEntry>;

    /// Initialize ownership before publishing the new directory entry.
    fn create_with_owner(
        &self, name: &str, node_type: NodeType, permission: NodePermission,
        owner: Option<(u32, u32)>,
    ) -> VfsResult<DirEntry> {
        let entry = self.create(name, node_type, permission)?;
        if owner.is_some()
            && let Err(err) = entry.update_metadata(MetadataUpdate {
                owner,
                ..Default::default()
            })
        {
            self.unlink(name)?;
            return Err(err);
        }
        Ok(entry)
    }

    /// The backend checks staged and persistent names under one namespace
    /// lock and rejects existing entries, including dangling symlinks.
    fn supports_exclusive_create(&self) -> bool { false }

    /// Reserve a regular file only in the backend index. The generation
    /// advances on final close. None leaves the name untouched.
    fn create_ephemeral(
        &self, _name: &FileName, _permission: NodePermission, _owner: Option<(u32, u32)>,
        _absent_at: Option<usize>, _generation: &'static core::sync::atomic::AtomicU64,
    ) -> VfsResult<Option<u32>> {
        Ok(None)
    }

    /// Nonblocking root-owned regular create. The backend must revalidate
    /// the complete snapshot and check all staged names under one lock.
    fn try_create_ephemeral(
        &self, _name: &FileName, _mode: NodePermission, _gid: u32,
        _epoch: usize, _generation: &'static core::sync::atomic::AtomicU64,
    ) -> Option<u32> { None }

    /// Only consume an unobserved, closed regular file. On a miss leave
    /// the namespace intact for normal mount, type and pin checks.
    fn unlink_ephemeral(&self, _edit: &mut StagedUnlink<'_, '_>) {}

    /// Non-blocking unlink for IRQ-off callers. Only a backend whose
    /// dentries pin inodes may commit this edit. Others leave it untouched.
    fn try_unlink_ephemeral(&self, _edit: &mut StagedUnlink<'_, '_>) {}

    /// A namespace version shared by every alias of this directory. Opt-in
    /// filesystems increment it once under their lock before each namespace edit.
    fn namespace_epoch(&self) -> Option<usize> {
        None
    }

    /// Returns `Some(gid)` if this directory has the `SET_GID` bit set.
    fn parent_setgid(&self) -> VfsResult<Option<u32>> {
        let parent = self.metadata()?;
        Ok(parent.mode.contains(NodePermission::SET_GID).then_some(parent.gid))
    }

    /// A complete directory snapshot observed this name absent at the given
    /// epoch. Backends may skip their duplicate check only after revalidation.
    fn create_at_epoch(
        &self, name: &FileName, ty: NodeType, permission: NodePermission,
        owner: Option<(u32, u32)>, _absent_at: Option<usize>,
    ) -> VfsResult<DirEntry> {
        self.create_with_owner(name.as_str(), ty, permission, owner)
    }

    /// Creates a link to a node.
    fn link(&self, name: &str, node: &DirEntry) -> VfsResult<DirEntry>;

    /// Whether the cached file dentry itself pins an unlinked on-disk inode.
    fn dentry_pins_inode(&self) -> bool { false }

    /// Unlinks a directory entry by name.
    ///
    /// If the entry is a non-empty directory, it should return `ENOTEMPTY`
    /// error.
    fn unlink(&self, name: &str) -> VfsResult<()>;

    fn unlink_key(&self, key: NameKey<'_>) -> VfsResult<()> {
        self.unlink(key.text())
    }

    /// Renames a directory entry, replacing the original entry (dst) if it
    /// already exists.
    ///
    /// If src and dst link to the same file, this should do nothing and return
    /// `Ok(())`.
    ///
    /// The caller should ensure:
    /// - If `src` is a directory, `dst` must not exist or be an empty
    ///   directory.
    /// - If `src` is not a directory, `dst` must not exist or not be a
    ///   directory.
    fn rename(&self, src_name: &str, dst_dir: &DirNode, dst_name: &str) -> VfsResult<()>;
}

/// Options for opening (or creating) a directory entry.
///
/// See [`DirNode::open_file`] for more details.
#[derive(Debug, Clone)]
pub struct OpenOptions<'a> {
    pub create: bool,
    pub create_new: bool,
    pub node_type: NodeType,
    pub permission: NodePermission,
    pub user: Option<(u32, u32)>, // (uid, gid)
    pub supplementary_groups: &'a [u32],
}

impl Default for OpenOptions<'_> {
    fn default() -> Self {
        Self {
            create: false,
            create_new: false,
            node_type: NodeType::RegularFile,
            permission: NodePermission::default(),
            user: None,
            supplementary_groups: &[],
        }
    }
}

pub struct DirNode {
    ops: Arc<dyn DirNodeOps>,
    cache: Mutex<DirChildren>,
}

impl Deref for DirNode {
    type Target = dyn NodeOps;

    fn deref(&self) -> &Self::Target {
        &*self.ops
    }
}

impl From<DirNode> for Arc<dyn NodeOps> {
    fn from(node: DirNode) -> Self {
        node.ops.clone()
    }
}

impl DirNode {
    pub fn new(ops: Arc<dyn DirNodeOps>) -> Self {
        Self {
            ops,
            cache: Mutex::default(),
        }
    }

    /// Construct a newly created, empty directory under the backend namespace
    /// lock. Its initial version belongs to this inode, not its parent.
    pub fn new_empty(ops: Arc<dyn DirNodeOps>) -> Self {
        let complete_at = ops.namespace_epoch();
        Self {
            ops,
            cache: Mutex::new(DirChildren { complete_at, ..Default::default() }),
        }
    }

    pub fn inner(&self) -> &Arc<dyn DirNodeOps> {
        &self.ops
    }

    /// Borrow the backend while the caller already owns a parent location.
    pub fn downcast_ref<T: DirNodeOps>(&self) -> Option<&T> {
        (self.ops.as_ref() as &dyn core::any::Any).downcast_ref()
    }

    pub fn downcast<T: DirNodeOps>(&self) -> VfsResult<Arc<T>> {
        self.ops
            .clone()
            .into_any()
            .downcast()
            .map_err(|_| VfsError::InvalidInput)
    }

    fn forget_entry(children: &mut DirChildren, name: &str) {
        if let Some((_, entry)) = children.remove(NameKey::new(name))
            && let Ok(dir) = entry.as_dir()
        {
            dir.forget();
        }
    }

    fn lookup_locked(&self, name: &str, children: &mut DirChildren) -> VfsResult<DirEntry> {
        let key = NameKey::new(name);
        if let Some(node) = children.get(key) {
            #[cfg(feature = "profile")]
            crate::profile::inc_dentry_hit();
            return Ok(node.clone());
        }
        #[cfg(feature = "profile")]
        crate::profile::inc_dentry_miss();
        let epoch = self.ops.namespace_epoch();
        if children.absent_at(name, epoch) {
            return Err(VfsError::NotFound);
        }
        let node = self.ops.lookup_key(key)?;
        if self.ops.is_cacheable() {
            children.accounted(name, epoch);
            children.entries.insert_unique(key.hash(), (key.owned(), node.clone()), |(n, _)| n.hash());
        }
        Ok(node)
    }

    fn open_locked(
        &self, name: &str, children: &mut DirChildren, options: &OpenOptions,
    ) -> VfsResult<DirEntry> {
        if !options.create {
            let node = self.lookup_locked(name, children)?;
            return if options.create_new { Err(VfsError::AlreadyExists) } else { Ok(node) };
        }
        let key = NameKey::new(name);
        let epoch = self.ops.namespace_epoch();
        let absent = children.absent_at(name, epoch);
        // Hold the insertion slot through the backend transaction. Publication
        // cannot allocate or probe again, and an error leaves the slot vacant.
        let slot = match children.entries.entry(key.hash(), |(n, _)| n.matches(key), |(n, _)| n.hash()) {
            Entry::Occupied(entry) => {
                #[cfg(feature = "profile")]
                crate::profile::inc_dentry_hit();
                return if options.create_new {
                    Err(VfsError::AlreadyExists)
                } else {
                    Ok(entry.get().1.clone())
                };
            }
            Entry::Vacant(slot) => slot,
        };
        #[cfg(feature = "profile")]
        crate::profile::inc_dentry_miss();
        let exclusive = options.create_new && options.node_type == NodeType::RegularFile
            && self.ops.supports_exclusive_create();
        if !absent && !exclusive {
            match self.ops.lookup_key(key) {
                Ok(node) => {
                    if self.ops.is_cacheable() {
                        slot.insert((key.owned(), node.clone()));
                        children.accounted(name, epoch);
                    }
                    return if options.create_new { Err(VfsError::AlreadyExists) } else { Ok(node) };
                }
                Err(err) if err.canonicalize() == VfsError::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        let owned = key.owned();
        let node = self.create_for_open(&owned, options, epoch.filter(|_| absent))?;
        Self::mark_created(&node);
        slot.insert((owned, node.clone()));
        children.advance(epoch);
        Ok(node)
    }

    /// Looks up a directory entry by name.
    pub fn lookup(&self, name: &str) -> VfsResult<DirEntry> {
        if name.len() > MAX_NAME_LEN {
            return Err(VfsError::NameTooLong);
        }
        // Fast path
        if self.ops.is_cacheable() {
            self.lookup_locked(name, &mut self.cache.lock())
        } else {
            self.ops.lookup(name)
        }
    }

    /// Looks up a directory entry by name in cache.
    pub fn lookup_cache(&self, name: &str) -> Option<DirEntry> {
        if self.ops.is_cacheable() {
            let hit = self.cache.lock().lookup_cached(NameKey::new(name)).cloned();
            #[cfg(feature = "profile")]
            if hit.is_some() {
                crate::profile::inc_dentry_hit();
            } else {
                crate::profile::inc_dentry_miss();
            }
            hit
        } else {
            None
        }
    }

    /// Inserts a directory entry into the cache.
    pub fn insert_cache(&self, name: String, entry: DirEntry) -> Option<DirEntry> {
        if self.ops.is_cacheable() {
            self.cache.lock().insert(NameKey::new(&name).owned(), entry)
        } else {
            None
        }
    }

    pub fn read_dir(&self, offset: u64, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        let Some(epoch) = self.ops.namespace_epoch() else {
            return self.ops.read_dir(offset, sink);
        };
        let scan = {
            let mut cache = self.cache.lock();
            if cache.complete_at == Some(epoch) && cache.backend_only == 0 {
                None
            } else if offset == 0 {
                Some(DirectoryScan { epoch, next: 0, names: HashTable::new() })
            } else {
                cache.scan.take().filter(|scan| scan.epoch == epoch && scan.next == offset)
            }
        };
        let Some(mut scan) = scan else { return self.ops.read_dir(offset, sink) };
        let mut full = false;
        let count = self.ops.read_dir(offset, &mut |name: &str, ino, ty, next| {
            if !sink.accept(name, ino, ty, next) {
                full = true;
                return false;
            }
            scan.next = next;
            if name != DOT && name != DOTDOT {
                let h = NameKey::new(name).hash();
                if scan.names.find(h, |s| s == name).is_none() {
                    scan.names.insert_unique(h, name.to_owned(), |s| NameKey::new(s).hash());
                }
            }
            true
        })?;
        let mut cache = self.cache.lock();
        if self.ops.namespace_epoch() == Some(epoch) {
            if full {
                cache.scan = Some(scan);
            } else {
                cache.listed = scan.names;
                cache.backend_only = 0;
                cache.complete_at = Some(epoch);
                cache.scan = None;
            }
        }
        Ok(count)
    }

    /// Creates a link to a node.
    pub fn link(&self, name: &str, node: &DirEntry) -> VfsResult<DirEntry> {
        verify_entry_name(name)?;

        let mut children = self.cache.lock();
        let epoch = self.ops.namespace_epoch();
        self.ops.link(name, node).inspect(|entry| {
            children.insert(NameKey::new(name).owned(), entry.clone());
            children.advance(epoch);
        })
    }

    /// Unlinks a directory entry by name.
    pub fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        verify_entry_name(name)?;

        let key = NameKey::new(name);
        let mut children = self.cache.lock();
        if !is_dir && self.ops.dentry_pins_inode() {
            let removed = if children.entries.is_empty() { None } else { children.remove(key) };
            if removed.is_some() {
                #[cfg(feature = "profile")]
                crate::profile::inc_dentry_hit();
            } else {
                #[cfg(feature = "profile")]
                crate::profile::inc_dentry_miss();
                // A nonzero backend-only count rules out a negative proof.
                // The backend returns the pre-edit epoch on success, so no
                // separate namespace version read is needed before probing.
                if children.backend_only != 0 {
                    let mut edit = StagedUnlink {
                        children: Some(DirCacheRef::Guard(children)),
                        key,
                    };
                    self.ops.unlink_ephemeral(&mut edit);
                    let Some(DirCacheRef::Guard(held)) = edit.children else { return Ok(()) };
                    children = held;
                }
            }
            let epoch = self.ops.namespace_epoch();
            if removed.is_none() && children.absent_at(name, epoch) {
                return Err(VfsError::NotFound);
            }
            return self.unlink_pinned(key, children, epoch, removed);
        }
        self.unlink_other(key, children, self.ops.namespace_epoch(), is_dir)
    }

    /// Non-blocking ephemeral-only unlink for IRQ-off fast paths.
    pub fn try_unlink_ephemeral(&self, name: &str) -> Option<VfsResult<()>> {
        if verify_entry_name(name).is_err() {
            return Some(Err(VfsError::InvalidInput));
        }
        self.try_unlink_ephemeral_leaf(name)
    }

    /// Non-blocking ephemeral-only unlink for a pre-validated leaf component.
    #[inline]
    pub fn try_unlink_ephemeral_leaf(&self, name: &str) -> Option<VfsResult<()>> {
        let children = self.cache.try_lock()?;
        if children.backend_only == 0 {
            return None;
        }
        let key = NameKey::new(name);
        if !children.entries.is_empty() && children.get(key).is_some() {
            return None;
        }
        let mut edit = StagedUnlink {
            children: Some(DirCacheRef::Guard(children)),
            key,
        };
        self.ops.try_unlink_ephemeral(&mut edit);
        edit.children.is_none().then_some(Ok(()))
    }

    /// Borrow `DirChildren` directly for a pinned UP IRQ-off unlink burst.
    /// Caller must ensure single-CPU IRQ-off exclusion and commit the removed
    /// count before releasing the borrow.
    #[inline(always)]
    pub unsafe fn try_borrow_create_burst_children(
        &self,
        expected_epoch: usize,
    ) -> Option<(&mut usize, &mut Option<usize>)> {
        if self.cache.is_locked() {
            return None;
        }
        let children = unsafe { &mut *self.cache.as_mut_ptr() };
        if !children.entries.is_empty()
            || !children.listed.is_empty()
            || children.complete_at != Some(expected_epoch)
        {
            return None;
        }
        Some((&mut children.backend_only, &mut children.complete_at))
    }

    #[inline(always)]
    pub unsafe fn try_borrow_burst_children(
        &self,
        expected_epoch: usize,
    ) -> Option<(&mut usize, &mut Option<usize>)> {
        if self.cache.is_locked() {
            return None;
        }
        let children = unsafe { &mut *self.cache.as_mut_ptr() };
        if children.backend_only <= 1
            || !children.entries.is_empty()
            || children.complete_at != Some(expected_epoch)
        {
            return None;
        }
        Some((&mut children.backend_only, &mut children.complete_at))
    }

    /// Zero-atomic IRQ-off unlink with caller-provided concrete backend closure
    /// (eliminates both `dyn DirNodeOps` vtable and `DirCacheRef::Guard` drop glue).
    #[inline(always)]
    pub unsafe fn try_unlink_ephemeral_with(
        &self,
        key: NameKey<'_>,
        f: impl FnOnce(NameKey<'_>) -> Option<usize>,
    ) -> Option<VfsResult<()>> {
        if self.cache.is_locked() {
            return None;
        }
        let children = unsafe { &mut *self.cache.as_mut_ptr() };
        if children.backend_only == 0 {
            return None;
        }
        if !children.entries.is_empty() && children.get(key).is_some() {
            return None;
        }
        let previous = f(key)?;
        if children.complete_at == Some(previous) {
            children.backend_only -= 1;
            children.complete_at = Some(previous.wrapping_add(1));
        } else {
            children.complete_at = None;
        }
        Some(Ok(()))
    }

    /// Zero-atomic IRQ-off unlink for single-CPU callers with IRQs disabled.
    /// # Safety
    /// Caller must ensure single-CPU execution with interrupts and preemption
    /// disabled for the entire duration of this call.
    #[inline]
    pub unsafe fn try_unlink_ephemeral_leaf_irq_off(&self, name: &str) -> Option<VfsResult<()>> {
        if self.cache.is_locked() {
            return None;
        }
        let children = unsafe { &mut *self.cache.as_mut_ptr() };
        if children.backend_only == 0 {
            return None;
        }
        let key = NameKey::new(name);
        if !children.entries.is_empty() && children.get(key).is_some() {
            return None;
        }
        let mut edit = StagedUnlink {
            children: Some(DirCacheRef::Local(children)),
            key,
        };
        self.ops.try_unlink_ephemeral(&mut edit);
        edit.children.is_none().then_some(Ok(()))
    }

    #[inline(never)]
    fn unlink_pinned(
        &self, key: NameKey<'_>, mut children: MutexGuard<'_, DirChildren>,
        epoch: Option<usize>, removed: Option<(FileName, DirEntry)>,
    ) -> VfsResult<()> {
        let name = key.text();
        let (removed_key, entry) = match removed {
            Some((k, entry)) => (Some(k), entry),
            None => (None, self.ops.lookup_key(key)?),
        };
        if entry.covered() {
            if let Some(k) = removed_key {
                children.insert(k, entry);
            }
            return Err(VfsError::ResourceBusy);
        }
        if entry.is_dir() {
            if let Some(k) = removed_key {
                children.insert(k, entry);
            }
            return Err(VfsError::IsADirectory);
        }
        // Release the lookup/cache pin before the backend counts live users.
        // Open files and mappings own independent references.
        let weak = entry.downgrade();
        drop(entry);
        if let Err(err) = self.ops.unlink_key(key) {
            if let Some(entry) = weak.upgrade() {
                children.insert(removed_key.unwrap_or_else(|| key.owned()), entry);
            }
            children.complete_at = None;
            children.scan = None;
            return Err(err);
        }
        if removed_key.is_none() {
            children.accounted(name, epoch);
        }
        if !children.listed.is_empty()
            && let Ok(slot) = children.listed.find_entry(key.hash(), |s| s == name)
        {
            slot.remove();
        }
        children.advance(epoch);
        Ok(())
    }

    #[inline(never)]
    fn unlink_other(
        &self, key: NameKey<'_>, mut children: MutexGuard<'_, DirChildren>,
        epoch: Option<usize>, is_dir: bool,
    ) -> VfsResult<()> {
        let name = key.text();
        let mut uncached = None;
        let entry = if let Some(entry) = children.get(key) {
            #[cfg(feature = "profile")]
            crate::profile::inc_dentry_hit();
            entry
        } else {
            #[cfg(feature = "profile")]
            crate::profile::inc_dentry_miss();
            if children.absent_at(name, epoch) {
                return Err(VfsError::NotFound);
            }
            uncached.insert(self.ops.lookup_key(key)?)
        };
        if entry.covered() {
            return Err(VfsError::ResourceBusy);
        }
        match (entry.is_dir(), is_dir) {
            (true, false) => return Err(VfsError::IsADirectory),
            (false, true) => return Err(VfsError::NotADirectory),
            _ => {}
        }

        self.ops.unlink_key(key).inspect(|_| {
            if is_dir { crate::invalidate_prefixes(); }
            Self::forget_entry(&mut children, name);
            if !children.listed.is_empty()
                && let Ok(slot) = children.listed.find_entry(key.hash(), |s| s == name)
            {
                slot.remove();
            }
            children.advance(epoch);
        })
    }

    /// Returns whether the directory contains children.
    pub fn has_children(&self) -> VfsResult<bool> {
        let mut has_children = false;
        self.ops.read_dir(0, &mut |name: &str, _, _, _| {
            if name != DOT && name != DOTDOT {
                has_children = true;
                false
            } else {
                true
            }
        })?;
        Ok(has_children)
    }

    fn mark_created(entry: &DirEntry) {
        if entry.is_dir() {
            crate::invalidate_prefixes();
        }
    }

    fn create_locked(
        &self,
        name: &str,
        node_type: NodeType,
        permission: NodePermission,
        owner: Option<(u32, u32)>,
        children: &mut DirChildren,
    ) -> VfsResult<DirEntry> {
        let epoch = self.ops.namespace_epoch();
        let key = NameKey::new(name);
        let complete = children.absent_at(name, epoch);
        let slot = children.entries.entry(key.hash(), |(n, _)| n.matches(key), |(n, _)| n.hash());
        let absent = complete && matches!(slot, Entry::Vacant(_));
        let owned = key.owned();
        let entry = self.ops.create_at_epoch(&owned, node_type, permission, owner, epoch.filter(|_| absent))?;
        Self::mark_created(&entry);
        slot.insert((owned, entry.clone()));
        children.advance(epoch);
        Ok(entry)
    }

    /// Creates a directory entry.
    pub fn create(
        &self,
        name: &str,
        node_type: NodeType,
        permission: NodePermission,
    ) -> VfsResult<DirEntry> {
        verify_entry_name(name)?;
        self.create_locked(name, node_type, permission, None, &mut self.cache.lock())
    }

    fn lock_both_cache<'a>(
        &'a self,
        other: &'a Self,
    ) -> (
        MutexGuard<'a, DirChildren>,
        Option<MutexGuard<'a, DirChildren>>,
    ) {
        let src_children = self.cache.lock();
        let dst_children = if core::ptr::eq(self, other) {
            None
        } else {
            Some(other.cache.lock())
        };
        (src_children, dst_children)
    }

    /// Renames a directory entry.
    pub fn rename(&self, src_name: &str, dst_dir: &Self, dst_name: &str) -> VfsResult<()> {
        verify_entry_name(src_name)?;
        verify_entry_name(dst_name)?;

        let (mut src_children, mut dst_children) = self.lock_both_cache(dst_dir);

        let src = self.lookup_locked(src_name, &mut src_children)?;
        if src.covered() {
            return Err(VfsError::ResourceBusy);
        }
        if let Ok(dst) = dst_dir.lookup_locked(
            dst_name,
            dst_children
                .as_mut()
                .map_or_else(|| src_children.deref_mut(), DerefMut::deref_mut),
        ) {
            if dst.covered() {
                return Err(VfsError::ResourceBusy);
            }
            if src.node_type() == NodeType::Directory {
                if let Ok(dir) = dst.as_dir()
                    && dir.has_children()?
                {
                    return Err(VfsError::DirectoryNotEmpty);
                }
            } else if dst.node_type() == NodeType::Directory {
                return Err(VfsError::IsADirectory);
            }
        }
        drop(src_children);
        drop(dst_children);

        let result = self.ops.rename(src_name, dst_dir, dst_name);
        {
            let (mut src_children, mut dst_children) = self.lock_both_cache(dst_dir);
            // Locks were released for the backend rename. A newer snapshot or
            // dentry may already have been installed by the time we evict the
            // two names, so neither cache can still prove names absent.
            src_children.complete_at = None;
            src_children.scan = None;
            if let Some(dst) = dst_children.as_mut() {
                dst.complete_at = None;
                dst.scan = None;
            }
            Self::forget_entry(&mut src_children, src_name);
            Self::forget_entry(
                dst_children
                    .as_mut()
                    .map_or_else(|| src_children.deref_mut(), DerefMut::deref_mut),
                dst_name,
            );
            crate::invalidate_prefixes();
        }
        result
    }

    /// Opens (or creates) a file in the directory.
    pub fn open_file(&self, name: &str, options: &OpenOptions) -> VfsResult<DirEntry> {
        verify_entry_name(name)?;

        self.open_locked(name, &mut self.cache.lock(), options)
    }

    /// A negative snapshot covers disk names only. The backend decides
    /// whether any pending entry already owns this name.
    #[inline]
    pub fn try_create_ephemeral(
        &self, name: &str, mode: NodePermission, gid: u32,
        generation: &'static core::sync::atomic::AtomicU64,
    ) -> Option<(u32, FileName)> {
        if name.is_empty() || name.len() > 16 || name.as_bytes().contains(&b'/') {
            return None;
        }
        verify_entry_name(name).ok()?;
        let mut children = self.cache.try_lock()?;
        let epoch = self.ops.namespace_epoch()?;
        let key = NameKey::new(name);
        if children.get(key).is_some() || !children.absent_from_snapshot_key(key, Some(epoch)) {
            return None;
        }
        // fs-name stores up to 16 bytes inline.
        let component = key.owned();
        let id = self.ops.try_create_ephemeral(&component, mode, gid, epoch, generation)?;
        children.backend_only += 1;
        children.advance(Some(epoch));
        Some((id, component))
    }

    /// Zero-atomic IRQ-off create with caller-provided concrete backend closure
    /// (eliminates both `dyn DirNodeOps` vtable calls).
    #[inline(always)]
    pub unsafe fn try_create_ephemeral_with(
        &self,
        key: NameKey<'_>,
        namespace_epoch: usize,
        f: impl FnOnce(&FileName) -> Option<u32>,
    ) -> Option<(u32, FileName)> {
        let name = key.text();
        if !key.is_verified_leaf() {
            if name.is_empty() || name.len() > 16 || name.as_bytes().contains(&b'/') {
                return None;
            }
            verify_entry_name(name).ok()?;
        }
        if self.cache.is_locked() {
            return None;
        }
        let children = unsafe { &mut *self.cache.as_mut_ptr() };
        if children.complete_at != Some(namespace_epoch)
            || (!children.entries.is_empty() && children.get(key).is_some())
            || (!children.listed.is_empty()
                && children.listed.find(key.hash(), |s| s == name).is_some())
        {
            return None;
        }
        let component = key.owned();
        let id = f(&component)?;
        children.backend_only += 1;
        children.complete_at = Some(namespace_epoch.wrapping_add(1));
        Some((id, component))
    }

    /// Zero-atomic IRQ-off create for single-CPU callers with IRQs disabled.
    /// # Safety
    /// Caller must ensure single-CPU execution with interrupts and preemption
    /// disabled for the entire duration of this call.
    #[inline]
    pub unsafe fn try_create_ephemeral_irq_off(
        &self, name: &str, mode: NodePermission, gid: u32,
        generation: &'static core::sync::atomic::AtomicU64,
    ) -> Option<(u32, FileName)> {
        if name.is_empty() || name.len() > 16 || name.as_bytes().contains(&b'/') {
            return None;
        }
        verify_entry_name(name).ok()?;
        if self.cache.is_locked() {
            return None;
        }
        let children = unsafe { &mut *self.cache.as_mut_ptr() };
        let epoch = self.ops.namespace_epoch()?;
        let key = NameKey::new(name);
        if (!children.entries.is_empty() && children.get(key).is_some())
            || !children.absent_from_snapshot_key(key, Some(epoch))
        {
            return None;
        }
        let component = key.owned();
        let id = self.ops.try_create_ephemeral(&component, mode, gid, epoch, generation)?;
        children.backend_only += 1;
        children.advance(Some(epoch));
        Some((id, component))
    }

    /// Try an exclusive regular-file create without allocating a dentry.
    pub fn create_ephemeral(
        &self, name: &str, options: &OpenOptions,
        generation: &'static core::sync::atomic::AtomicU64,
    ) -> VfsResult<Option<(u32, FileName)>> {
        verify_entry_name(name)?;
        if !options.create || !options.create_new || options.node_type != NodeType::RegularFile
            || !self.ops.supports_exclusive_create()
        {
            return Ok(None);
        }
        let mut children = self.cache.lock();
        if children.complete_at.is_none()
            && children.backend_only == 0
            && let Some(epoch) = self.ops.namespace_epoch()
        {
            drop(children);
            const PREWARM_LIMIT: usize = 256;
            let mut names = HashTable::new();
            let mut overflow = false;
            if self.ops.read_dir(0, &mut |entry_name: &str, _, _, _| {
                if entry_name != DOT && entry_name != DOTDOT {
                    if names.len() >= PREWARM_LIMIT {
                        overflow = true;
                        return false;
                    }
                    let h = NameKey::new(entry_name).hash();
                    if names.find(h, |s| s == entry_name).is_none() {
                        names.insert_unique(h, entry_name.to_owned(), |s| NameKey::new(s).hash());
                    }
                }
                true
            }).is_ok()
                && !overflow
                && self.ops.namespace_epoch() == Some(epoch)
            {
                children = self.cache.lock();
                if children.complete_at.is_none() && children.backend_only == 0 {
                    children.listed = names;
                    children.complete_at = Some(epoch);
                }
            } else {
                children = self.cache.lock();
            }
        }
        let key = NameKey::new(name);
        if children.get(key).is_some() {
            return Err(VfsError::AlreadyExists);
        }
        let epoch = self.ops.namespace_epoch();
        let absent = children.absent_from_snapshot(name, epoch);
        let (permission, owner) = self.creation_attrs(options)?;
        let component = key.owned();
        let id = self.ops.create_ephemeral(
            &component, permission, owner, epoch.filter(|_| absent), generation,
        )?;
        Ok(id.map(|id| {
            children.backend_only += 1;
            children.advance(epoch);
            (id, component)
        }))
    }

    fn create_for_open(&self, name: &FileName, options: &OpenOptions, absent_at: Option<usize>) -> VfsResult<DirEntry> {
        let (permission, owner) = self.creation_attrs(options)?;
        self.ops.create_at_epoch(name, options.node_type, permission, owner, absent_at)
    }

    fn creation_attrs(&self, options: &OpenOptions) -> VfsResult<(NodePermission, Option<(u32, u32)>)> {
        let mut permission = options.permission;
        let mut owner = options.user;
        if let Some((uid, gid)) = owner
            && let Some(parent_gid) = self.ops.parent_setgid()?
        {
            owner = Some((uid, parent_gid));
            if options.node_type == NodeType::Directory {
                permission.insert(NodePermission::SET_GID);
            } else if uid != 0
                && permission.contains(NodePermission::GROUP_EXEC)
                && gid != parent_gid
                && !options.supplementary_groups.contains(&parent_gid)
            {
                permission.remove(NodePermission::SET_GID);
            }
        }
        Ok((permission, owner))
    }

    /// Clears the cache of directory entries & user data, allowing them to be
    /// released.
    pub(crate) fn forget(&self) {
        for (_, child) in mem::take(self.cache.lock().deref_mut()).entries {
            if let Ok(dir) = child.as_dir() {
                dir.forget();
            }
        }
    }
}
