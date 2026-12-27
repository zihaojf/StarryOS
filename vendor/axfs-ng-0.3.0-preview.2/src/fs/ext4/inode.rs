use alloc::sync::Arc;
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::Context,
};

use axfs_ng_vfs::{
    DeviceId, DirEntry, DirEntrySink, DirNode, DirNodeOps, FileNode, FileNodeOps, FilesystemOps,
    Metadata, MetadataUpdate, NodeFlags, NodeOps, NodePermission, NodeType, Reference, VfsError,
    FileName, NameKey, VfsResult, WeakDirEntry,
};
use axpoll::{IoEvents, Pollable};
use lwext4_rust::{FileAttr, InodeType};

use super::{
    Ext4Filesystem,
    util::{LwExt4Filesystem, into_vfs_err, into_vfs_type},
};

pub struct Inode {
    fs: Arc<Ext4Filesystem>,
    ino: u32,
    this: Option<WeakDirEntry>,
    // 0 = unknown, 1 = no SET_GID, >= 2 = SET_GID with gid = val - 2
    setgid: AtomicU64,
    // Shared by all opens of a newly staged inode. Never inferred from O_CREAT.
    initially_empty: AtomicBool,
}

impl Inode {
    pub(crate) fn new(fs: Arc<Ext4Filesystem>, ino: u32, this: Option<WeakDirEntry>) -> Arc<Self> {
        Self::with_initial_state(fs, ino, this, false)
    }

    fn with_initial_state(
        fs: Arc<Ext4Filesystem>, ino: u32, this: Option<WeakDirEntry>, empty: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            fs,
            ino,
            this,
            setgid: AtomicU64::new(0),
            initially_empty: AtomicBool::new(empty),
        })
    }

    #[inline(always)]
    pub(crate) fn namespace_epoch_direct(&self) -> usize {
        self.fs.namespace_epoch(self.ino).load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub(crate) unsafe fn try_borrow_burst_fs(
        &self,
    ) -> Option<(u32, usize, &mut super::util::LwExt4Filesystem)> {
        let (epoch, fs) = unsafe { self.fs.try_borrow_burst_fs(self.ino)? };
        Some((self.ino, epoch, fs))
    }

    #[inline(always)]
    pub(crate) fn advance_namespace_epoch(&self, delta: usize) {
        self.fs.advance_namespace_epoch(self.ino, delta);
    }

    #[inline(always)]
    pub(crate) fn try_unlink_ephemeral_direct(&self, key: NameKey<'_>) -> Option<usize> {
        self.fs.try_unlink_ephemeral_direct(self.ino, key)
    }

    #[inline(always)]
    pub(crate) fn try_create_ephemeral_direct(
        &self,
        name: &FileName,
        mode: NodePermission,
        gid: u32,
        epoch: usize,
        generation: &'static AtomicU64,
    ) -> Option<u32> {
        let gid = match self.setgid.load(Ordering::Relaxed) {
            0 => return None,
            1 => gid,
            cached => (cached - 2) as u32,
        };
        self.fs.try_create_ephemeral_direct_unlocked(
            self.ino, name, mode.bits() as _, gid, epoch, generation,
        )
    }

    // First cache publication and first write compete for this fact. Direct
    // I/O and resizing also revoke it, even if the original fd is still lazy.
    pub(super) fn take_initial_empty(&self) -> bool {
        self.initially_empty.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn can_stage_initial(&self) -> bool {
        self.initially_empty.load(Ordering::Acquire)
    }

    pub(crate) fn stage_initial(
        &self, data: crate::highlevel::InitialData,
    ) -> Result<(), crate::highlevel::InitialData> {
        // A concurrent active_cache either wins the flag (replay into that
        // cache), or must obtain the length under this same filesystem lock.
        // Pending IDs are never reused. An unmaterialized empty inode has
        // no disk metadata LRU entry or clean page, and no name changes here.
        self.fs.lock().try_stage_initial(self.ino, data, || self.take_initial_empty())
    }

    #[inline]
    pub(crate) fn try_append_ephemeral_zeroes(&self, id: u32, offset: usize, len: usize) -> bool {
        let Some(mut fs) = self.fs.try_lock() else { return false };
        fs.try_append_ephemeral_zeroes(id, offset, len)
    }

    #[inline(always)]
    pub(crate) unsafe fn try_append_ephemeral_zeroes_irq_off(
        &self, id: u32, offset: usize, len: usize,
    ) -> bool {
        unsafe { self.fs.try_append_ephemeral_zeroes_irq_off(id, offset, len) }
    }

    #[inline(always)]
    pub(crate) fn try_fill_staged<const NEW_PAGE: bool>(
        &self, old: u64, end: u64, fill: impl FnOnce() -> bool,
    ) -> bool {
        !self.initially_empty.load(Ordering::Acquire)
            && self.fs.try_fill_staged::<NEW_PAGE>(self.ino, old, end, fill)
    }

    #[inline(always)]
    pub(crate) fn can_grow_staged(&self, old: u64, window_end: u64) -> bool {
        !self.initially_empty.load(Ordering::Acquire)
            && self.fs.can_grow_staged(self.ino, old, window_end)
    }

    #[inline(always)]
    pub(crate) fn commit_staged_window(&self, old: u64, end: u64) -> bool {
        !self.initially_empty.load(Ordering::Acquire)
            && self.fs.commit_staged_window(self.ino, old, end)
    }

    pub(crate) fn write_ephemeral(
        &self, id: u32, offset: usize, data: crate::highlevel::InitialData,
    ) -> Result<(), crate::highlevel::InitialData> {
        self.fs.lock().write_ephemeral(id, offset, data)
    }

    /// Resolve by the original id, even after rename, unlink or publication.
    /// file_node serializes the transition with every name-based lookup.
    pub(crate) fn promote_ephemeral(&self, id: u32, reference: Reference) -> DirEntry {
        let node = self.pinned(&mut self.fs.lock(), id);
        DirEntry::new_file(FileNode::new(node), NodeType::RegularFile, reference)
    }

    // A delayed file keeps its virtual inode number after materialization.
    fn has_delayed_id(&self) -> bool {
        self.ino >= 1 << 31
    }

    pub(crate) fn delayed_cache(self: &Arc<Self>) -> Option<Arc<crate::highlevel::CachedFileShared>> {
        self.has_delayed_id().then(|| self.fs.active_cache(self.ino, self))
    }

    pub(crate) fn mapping_slot(&self) -> Arc<crate::highlevel::ClosedMapping> {
        self.fs.mapping_slot(self.ino)
    }

    pub(crate) fn write_on_close(&self, data: &[u8], offset: u64) -> VfsResult<usize> {
        self.initially_empty.store(false, Ordering::Release);
        self.fs.write_bytes_on_close(self.ino, data, offset)
    }

    pub(crate) fn has_other_cache_owner(&self, shared: &Arc<crate::highlevel::CachedFileShared>) -> bool {
        self.fs.has_other_cache_owner(shared)
    }

    pub(crate) fn get_retained(&self) -> Option<Arc<crate::highlevel::CachedFileShared>> {
        let _io = self.fs.retained_io.lock();
        self.fs.get_retained(self.ino)
    }

    pub(crate) fn retain_shared(&self, shared: Arc<crate::highlevel::CachedFileShared>) {
        let _io = self.fs.retained_io.lock();
        if self.fs.lock().is_orphan(self.ino) {
            // Other handles to an unlinked inode still need these bytes.
            if let Err(err) = self.fs.flush_retained_shared(self.ino, &shared) {
                log::warn!("Failed to flush open orphan: {err:?}");
            }
            return;
        }
        self.flush_detached(self.fs.retain_shared(self.ino, &shared));
    }

    fn flush_detached(&self, caches: impl IntoIterator<Item = (u32, Arc<crate::highlevel::CachedFileShared>)>) {
        for (ev_ino, ev_shared) in caches {
            if ev_shared.donate_on_eviction(&self.fs, ev_ino) {
                continue;
            }
            if let Err(err) = self.fs.flush_retained_shared(ev_ino, &ev_shared) {
                log::warn!("Failed to flush evicted cached file {ev_ino}: {err:?}");
            }
        }
    }

    #[cfg(feature = "times")]
    pub(crate) fn defer_close(
        &self, cache: &mut crate::highlevel::CachedFile,
        atime: Option<core::time::Duration>, mtime: core::time::Duration,
    ) -> bool {
        let _io = self.fs.retained_io.lock();
        if cache.transfer_on_close(&self.fs, self.ino, atime, mtime) {
            return true;
        }
        let shared = cache.close_shared();
        // A page-cache miss can acquire the filesystem lock. Count the
        // pages first, without holding either the filesystem or LRU lock.
        let pages = shared.page_count();
        let detached = {
            let mut fs = self.fs.lock();
            if fs.is_orphan(self.ino) { return false; }
            let detached = self.fs.try_retain_on_close(self.ino, shared, pages);
            // Another open may still own the cache. Its eventual last close
            // handles retention, but this close must publish timestamps now.
            if self.has_delayed_id() && fs.stage_close_times(self.ino, atime, mtime) {
                detached.unwrap_or_default()
            } else if let Some(detached) = detached {
                self.fs.defer_times(self.ino, shared, atime, mtime);
                detached
            } else {
                return false;
            }
        };
        self.flush_detached(detached);
        true
    }

    #[cfg(feature = "times")]
    pub(crate) fn write_close_times(
        &self, atime: Option<core::time::Duration>, mtime: core::time::Duration,
    ) -> VfsResult<()> {
        let mut fs = self.fs.lock_for_update();
        self.fs.flush_times(&mut fs, self.ino)?;
        self.fs.invalidate_metadata_inode(self.ino);
        fs.write_close_times(self.ino, atime, mtime).map_err(into_vfs_err)
    }

    pub(crate) fn finish_sync(&self) -> VfsResult<()> {
        self.fs.finish_file_sync(self.ino)
    }

    pub(crate) fn flush_and_evict_retained(&self) -> VfsResult<()> {
        self.initially_empty.store(false, Ordering::Release);
        let _io = self.fs.retained_io.lock();
        if let Some(shared) = self.fs.pop_retained(self.ino) {
            self.fs.flush_retained_shared(self.ino, &shared)?;
        }
        Ok(())
    }

    fn metadata_from_attr(attr: &FileAttr) -> Metadata {
        Metadata {
            inode: attr.ino as _,
            device: attr.device,
            nlink: attr.nlink,
            mode: NodePermission::from_bits_truncate(attr.mode as u16),
            node_type: into_vfs_type(attr.node_type),
            uid: attr.uid,
            gid: attr.gid,
            size: attr.size,
            block_size: attr.block_size,
            blocks: attr.blocks,
            rdev: DeviceId::default(),
            atime: attr.atime,
            mtime: attr.mtime,
            ctime: attr.ctime,
        }
    }

    fn pinned(&self, fs: &mut LwExt4Filesystem, ino: u32) -> Arc<Self> {
        let empty = fs.pristine_ephemeral(ino);
        fs.file_node(ino, || Self::with_initial_state(self.fs.clone(), ino, None, empty))
    }

    fn create_entry(&self, fs: &mut LwExt4Filesystem, entry: &lwext4_rust::DirEntry, name: &str) -> DirEntry {
        let reference = Reference::from_name(
            self.this.as_ref().and_then(WeakDirEntry::upgrade),
            name,
        );
        if entry.inode_type() == InodeType::Directory {
            DirEntry::new_dir(
                |this| DirNode::new(Inode::new(self.fs.clone(), entry.ino(), Some(this))),
                reference,
            )
        } else {
            DirEntry::new_file(
                FileNode::new(self.pinned(fs, fs.visible_ino(entry.ino()))),
                into_vfs_type(entry.inode_type()),
                reference,
            )
        }
    }

    fn lookup_locked(&self, fs: &mut LwExt4Filesystem, key: NameKey<'_>) -> VfsResult<DirEntry> {
        let name = key.text();
        if let Some(id) = fs.pending_key_for_node(self.ino, key).map_err(into_vfs_err)? {
            let reference = Reference::from_file_name(self.this.as_ref().and_then(WeakDirEntry::upgrade), key.owned());
            return Ok(DirEntry::new_file(FileNode::new(self.pinned(fs,id)),NodeType::RegularFile,reference));
        }
        let mut result = fs.lookup(self.ino, name).map_err(into_vfs_err).inspect_err(|err| {
            if *err == VfsError::NotFound {
                self.fs.remember_missing(self.ino, name);
            }
        })?;
        let entry = result.entry();
        Ok(self.create_entry(fs, &entry, name))
    }

    fn update_ctime_locked(&self, fs: &mut LwExt4Filesystem, ino: u32) -> VfsResult<()> {
        #[cfg(feature = "times")]
        self.fs.flush_times(fs, ino)?;
        fs.update_attrs(ino, None, None, None, None)
        .map_err(into_vfs_err)
    }
}

impl NodeOps for Inode {
    fn inode(&self) -> u64 {
        self.ino as _
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        if let Some(metadata) = self.fs.cached_metadata(self.ino) {
            return Ok(metadata);
        }
        let mut fs = self.fs.lock();
        // Do not duplicate a staged inode in the disk metadata LRU. Close
        // updates its times in place, and a later stat observes them directly.
        if self.has_delayed_id() && let Some(attr) = fs.staged_attr(self.ino) {
            return Ok(Self::metadata_from_attr(attr));
        }
        let mut attr = FileAttr::default();
        fs.get_attr(self.ino, &mut attr).map_err(into_vfs_err)?;
        let mut metadata = Self::metadata_from_attr(&attr);
        #[cfg(feature = "times")]
        self.fs.overlay_times(self.ino, &mut metadata);
        self.fs.cache_metadata(self.ino, &metadata);
        Ok(metadata)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.setgid.store(0, Ordering::Release);
        let mut fs = self.fs.lock_for_update();
        self.fs.invalidate_metadata_inode(self.ino);
        #[cfg(feature = "times")]
        self.fs.flush_times(&mut fs, self.ino)?;
        fs.update_attrs(self.ino, update.mode.map(|m| m.bits() as u32),
                        update.owner, update.atime, update.mtime)
        .map_err(into_vfs_err)?;
        Ok(())
    }

    fn len(&self) -> VfsResult<u64> {
        if self.has_delayed_id() {
            return self.fs.lock().length(self.ino).map_err(into_vfs_err);
        }
        Ok(self.metadata()?.size)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        &*self.fs
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        let mut fs = self.fs.lock();
        fs.sync_inode_data(self.ino).map_err(into_vfs_err)?;
        #[cfg(feature = "times")]
        self.fs.flush_times(&mut fs, self.ino)?;
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::BLOCKING | NodeFlags::POLL_ALWAYS_READY
    }
}

impl FileNodeOps for Inode {
    fn try_metadata(&self) -> Option<Metadata> {
        // Unpublished inodes keep authoritative attributes in the delayed
        // table, never in the disk LRU. Their ID survives publication.
        if self.has_delayed_id() {
            let mut fs = self.fs.try_lock()?;
            if let Some(attr) = fs.staged_attr(self.ino) {
                return Some(Self::metadata_from_attr(attr));
            }
        }
        self.fs.cached_metadata(self.ino)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.fs
            .lock()
            .read_at(self.ino, buf, offset)
            .map_err(into_vfs_err)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.initially_empty.store(false, Ordering::Release);
        let mut fs = self.fs.lock_for_update();
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_pages(self.ino);
        fs.write_at(self.ino, buf, offset)
            .map_err(into_vfs_err)
    }

    fn write_pages_at(&self, pages: &[&[u8]], total_bytes: usize, offset: u64) -> VfsResult<usize> {
        self.initially_empty.store(false, Ordering::Release);
        let mut fs = self.fs.lock_for_update();
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_pages(self.ino);
        let mut written = 0usize;
        for &page in pages {
            let left = total_bytes.saturating_sub(written);
            if left == 0 {
                break;
            }
            let chunk = &page[..page.len().min(left)];
            let n = fs.write_at(self.ino, chunk, offset + written as u64)
                .map_err(into_vfs_err)?;
            written += n;
            if n != chunk.len() {
                break;
            }
        }
        Ok(written)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        self.initially_empty.store(false, Ordering::Release);
        let mut fs = self.fs.lock_for_update();
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_pages(self.ino);
        let length = fs
            .length(self.ino)
            .map_err(into_vfs_err)?;
        let written = fs.write_at(self.ino, buf, length).map_err(into_vfs_err)?;
        Ok((written, length + written as u64))
    }

    fn ensure_len(&self, end: u64) -> VfsResult<()> {
        self.initially_empty.store(false, Ordering::Release);
        self.fs.ensure_len_raw(self.ino, end)
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        self.initially_empty.store(false, Ordering::Release);
        let mut fs = self.fs.lock_for_update();
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_pages(self.ino);
        fs.set_len(self.ino, len).map_err(into_vfs_err)
    }

    fn set_symlink(&self, target: &str) -> VfsResult<()> {
        let mut fs = self.fs.lock_for_update();
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_pages(self.ino);
        fs.set_symlink(self.ino, target.as_bytes())
            .map_err(into_vfs_err)
    }
}

impl Pollable for Inode {
    fn poll(&self) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }

    fn register(&self, _context: &mut Context<'_>, _events: IoEvents) {}
}

impl DirNodeOps for Inode {
    fn read_dir(&self, offset: u64, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        let mut fs = self.fs.lock();
        const PENDING_COOKIE: u64 = 1 << 62;
        let mut count = 0;
        if offset < PENDING_COOKIE {
            let mut reader = fs.read_dir(self.ino, offset).map_err(into_vfs_err)?;
            // Advancing the ext4 iterator invalidates its entry. Keep the name
            // on the stack while obtaining the next getdents cookie.
            let mut scratch = [0u8; 255];
            while let Some(entry) = reader.current() {
                let raw = entry.name();
                let bytes = scratch.get_mut(..raw.len()).ok_or(VfsError::InvalidData)?;
                bytes.copy_from_slice(raw);
                let name = core::str::from_utf8(bytes).map_err(|_| VfsError::InvalidData)?;
                let ino = fs.visible_ino(entry.ino()) as u64;
                let node_type = into_vfs_type(entry.inode_type());
                reader.step().map_err(into_vfs_err)?;
                if fs.has_cookie(self.ino,ino as u32,name) { continue; }
                if !sink.accept(name, ino, node_type, reader.offset()) {
                    return Ok(count);
                }
                count += 1;
            }
        }
        for (id,name) in fs.pending_entries(self.ino,offset.saturating_sub(PENDING_COOKIE) as u32).map_err(into_vfs_err)? {
            if !sink.accept(name,id as u64,NodeType::RegularFile,PENDING_COOKIE + id as u64) { break; }
            count+=1;
        }
        Ok(count)
    }

    fn lookup(&self, name: &str) -> VfsResult<DirEntry> {
        self.lookup_key(NameKey::new(name))
    }

    fn lookup_key(&self, key: NameKey<'_>) -> VfsResult<DirEntry> {
        self.lookup_locked(&mut self.fs.lock(), key)
    }

    fn create(
        &self,
        name: &str,
        node_type: NodeType,
        permission: NodePermission,
    ) -> VfsResult<DirEntry> {
        self.create_with_owner(name, node_type, permission, None)
    }

    fn create_with_owner(
        &self, name: &str, node_type: NodeType, permission: NodePermission,
        owner: Option<(u32, u32)>,
    ) -> VfsResult<DirEntry> {
        self.create_at_epoch(&NameKey::new(name).owned(), node_type, permission, owner, None)
    }

    fn supports_exclusive_create(&self) -> bool { true }

    fn namespace_epoch(&self) -> Option<usize> {
        Some(self.fs.namespace_epoch(self.ino).load(Ordering::Acquire))
    }

    fn parent_setgid(&self) -> VfsResult<Option<u32>> {
        let cached = self.setgid.load(Ordering::Acquire);
        if cached == 1 {
            return Ok(None);
        }
        if cached >= 2 {
            return Ok(Some((cached - 2) as u32));
        }
        let meta = self.metadata()?;
        let res = meta.mode.contains(NodePermission::SET_GID).then_some(meta.gid);
        self.setgid
            .store(res.map_or(1, |g| g as u64 + 2), Ordering::Release);
        Ok(res)
    }

    fn try_create_ephemeral(
        &self, name: &FileName, mode: NodePermission, gid: u32,
        epoch: usize, generation: &'static AtomicU64,
    ) -> Option<u32> {
        let mut fs = self.fs.try_lock_for_create(self.ino, epoch)?;
        // Root creating a regular file inherits the parent group, but
        // does not inherit the mode bit or need a group membership check.
        let gid = match self.setgid.load(Ordering::Relaxed) {
            0 => return None,
            1 => gid,
            cached => (cached - 2) as u32,
        };
        let id = fs.try_defer_ephemeral(self.ino, name, mode.bits() as _, gid, generation)?;
        self.fs.bump_namespace_epoch(self.ino);
        Some(id)
    }

    fn create_ephemeral(
        &self, name: &FileName, permission: NodePermission, owner: Option<(u32, u32)>,
        absent_at: Option<usize>, generation: &'static AtomicU64,
    ) -> VfsResult<Option<u32>> {
        let (mut fs, absent) = self.fs.lock_for_create(self.ino, name.as_str(), absent_at);
        let id = fs.defer_ephemeral(
            self.ino, name, permission.bits() as _, owner, absent, generation,
        ).map_err(into_vfs_err)?;
        if id.is_some() {
            self.fs.invalidate_metadata_inode(self.ino);
        }
        Ok(id)
    }

    fn unlink_ephemeral(&self, edit: &mut axfs_ng_vfs::StagedUnlink<'_, '_>) {
        self.fs.unlink_ephemeral_into::<false>(self.ino, edit);
    }

    fn try_unlink_ephemeral(&self, edit: &mut axfs_ng_vfs::StagedUnlink<'_, '_>) {
        self.fs.unlink_ephemeral_into::<true>(self.ino, edit);
    }

    fn create_at_epoch(
        &self, component: &FileName, node_type: NodeType, permission: NodePermission,
        owner: Option<(u32, u32)>, absent_at: Option<usize>,
    ) -> VfsResult<DirEntry> {
        let inode_type = match node_type {
            NodeType::Fifo => InodeType::Fifo,
            NodeType::CharacterDevice => InodeType::CharacterDevice,
            NodeType::Directory => InodeType::Directory,
            NodeType::BlockDevice => InodeType::BlockDevice,
            NodeType::RegularFile => InodeType::RegularFile,
            NodeType::Symlink => InodeType::Symlink,
            NodeType::Socket => InodeType::Socket,
            NodeType::Unknown => {
                return Err(VfsError::InvalidData);
            }
        };
        let name = component.as_str();
        let (mut fs, absent) = self.fs.lock_for_create(self.ino, name, absent_at);
        let reference = || Reference::from_file_name(
            self.this.as_ref().and_then(WeakDirEntry::upgrade), component.clone(),
        );
        if node_type == NodeType::RegularFile
            && let Some(node) = fs.defer_regular_node(
                self.ino, component, permission.bits() as _, owner, absent,
                |id| Self::with_initial_state(self.fs.clone(), id, None, true),
            ).map_err(into_vfs_err)?
        {
            self.fs.invalidate_metadata_inode(self.ino);
            drop(fs);
            return Ok(DirEntry::new_file(FileNode::new(node), node_type, reference()));
        }
        // Non-regular files and the immediate allocation fallback still need
        // a disk absence check. create_with_attrs checks the pending index.
        if !absent {
            match fs.lookup(self.ino, name).map_err(into_vfs_err) {
                Ok(_) => return Err(VfsError::AlreadyExists),
                Err(VfsError::NotFound) => {}
                Err(err) => return Err(err),
            }
        }
        let reference = reference();
        let attr = fs.create_with_attrs(self.ino, name, inode_type, permission.bits() as _, owner)
            .map_err(into_vfs_err)?;
        let ino = attr.ino;
        self.fs.invalidate_pages(ino);
        self.fs.replace_metadata_inodes(self.ino, ino, Self::metadata_from_attr(&attr));
        Ok(if node_type == NodeType::Directory {
            // Reuse of a directory inode must invalidate its old snapshot.
            self.fs.bump_namespace_epoch(ino);
            DirEntry::new_dir(
                |this| DirNode::new_empty(Inode::new(self.fs.clone(), ino, Some(this))),
                reference,
            )
        } else {
            DirEntry::new_file(
                FileNode::new(self.pinned(&mut fs, ino)),
                node_type,
                reference,
            )
        })
    }

    fn link(&self, name: &str, node: &DirEntry) -> VfsResult<DirEntry> {
        let mut fs = self.fs.lock_for_namespace_update(self.ino, None);
        let target_ino = node.inode() as u32;
        fs.link(self.ino, name, target_ino)
            .map_err(into_vfs_err)?;
        self.update_ctime_locked(&mut fs, target_ino)?;
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_metadata_inode(target_ino);
        self.lookup_locked(&mut fs, NameKey::new(name))
    }

    fn dentry_pins_inode(&self) -> bool { true }

    fn unlink(&self, name: &str) -> VfsResult<()> {
        self.unlink_key(NameKey::new(name))
    }

    fn unlink_key(&self, key: NameKey<'_>) -> VfsResult<()> {
        let _io = self.fs.retained_io.lock();
        let detached = {
            let mut fs = self.fs.lock_for_namespace_update(self.ino, None);
            let (child, still_linked) = fs
                .unlink_key_with_status(self.ino, key, |child| self.fs.invalidate_pages(child))
                .map_err(into_vfs_err)?;
            self.fs.invalidate_metadata_pair(self.ino, child);
            if still_linked {
                None
            } else {
                let live = fs.is_orphan(child);
                let pin = live.then(|| fs.pin(child));
                let shared = if live {
                    self.fs.pop_retained(child)
                } else {
                    #[cfg(feature = "times")]
                    self.fs.discard_times(child);
                    self.fs.forget_unlinked(child)
                };
                shared.map(|shared| (child, shared, pin))
            }
        };
        if let Some((ino, shared, pin)) = detached {
            if pin.is_some() {
                self.fs.flush_retained_shared(ino, &shared)?;
            } else {
                // Neither a namespace entry nor a live pin can reach this
                // detached cache. Release the mount before returning frames.
                drop(_io);
                shared.discard_dirty();
            }
        }
        Ok(())
    }

    fn rename(&self, src_name: &str, dst_dir: &DirNode, dst_name: &str) -> VfsResult<()> {
        let dst_dir: Arc<Self> = dst_dir.downcast().map_err(|_| VfsError::InvalidInput)?;
        // Flush any retained dirty caches outside the filesystem lock so an
        // overwritten destination inode cannot keep stale dirty pages.
        let _io = self.fs.retained_io.lock();
        for (ino, shared) in self.fs.snapshot_retained() {
            self.fs.flush_retained_shared(ino, &shared)?;
            self.fs.pop_retained(ino);
        }
        let mut fs = self.fs.lock_for_namespace_update(self.ino, Some(dst_dir.ino));
        self.fs.invalidate_all_metadata();
        self.fs.invalidate_namespace_pages();
        fs.rename(self.ino, src_name, dst_dir.ino, dst_name)
            .map_err(into_vfs_err)
    }
}
