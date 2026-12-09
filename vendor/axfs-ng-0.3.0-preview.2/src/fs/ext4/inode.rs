use alloc::{borrow::ToOwned, string::String, sync::Arc};
use core::{any::Any, task::Context};

use axfs_ng_vfs::{
    DeviceId, DirEntry, DirEntrySink, DirNode, DirNodeOps, FileNode, FileNodeOps, FilesystemOps,
    Metadata, MetadataUpdate, NodeFlags, NodeOps, NodePermission, NodeType, Reference, VfsError,
    VfsResult, WeakDirEntry,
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
    _pin: Option<Arc<()>>,
    this: Option<WeakDirEntry>,
}

impl Inode {
    pub(crate) fn new(fs: Arc<Ext4Filesystem>, ino: u32, this: Option<WeakDirEntry>) -> Arc<Self> {
        Arc::new(Self {
            _pin: None,
            fs,
            ino,
            this,
        })
    }

    pub(crate) fn mapping_slot(&self) -> Arc<crate::highlevel::ClosedMapping> {
        self.fs.mapping_slot(self.ino)
    }

    pub(crate) fn write_on_close(&self, data: &[u8], offset: u64) -> VfsResult<usize> {
        self.fs.write_bytes_on_close(self.ino, data, offset)
    }

    pub(crate) fn set_pending_size(&self, size: u64) {
        self.fs.set_pending_size(self.ino, size);
    }

    pub(crate) fn clear_pending_size(&self) {
        self.fs.clear_pending_size(self.ino);
    }

    pub(crate) fn get_retained(&self) -> Option<Arc<crate::highlevel::CachedFileShared>> {
        self.fs.get_retained(self.ino)
    }

    pub(crate) fn retain_shared(&self, shared: Arc<crate::highlevel::CachedFileShared>) {
        for (ev_ino, ev_shared) in self.fs.retain_shared(self.ino, shared) {
            if let Err(err) = self.fs.flush_retained_shared(ev_ino, &ev_shared) {
                log::warn!("Failed to flush evicted cached file {ev_ino}: {err:?}");
            }
        }
    }

    pub(crate) fn flush_and_evict_retained(&self) -> VfsResult<()> {
        if let Some(shared) = self.fs.pop_retained(self.ino) {
            self.fs.flush_retained_shared(self.ino, &shared)?;
        }
        Ok(())
    }

    fn pinned(&self, fs: &mut LwExt4Filesystem, ino: u32) -> Arc<Self> {
        Arc::new(Self { fs: self.fs.clone(), ino, this: None, _pin: Some(fs.pin(ino)) })
    }

    fn create_entry(&self, fs: &mut LwExt4Filesystem, entry: &lwext4_rust::DirEntry, name: impl Into<String>) -> DirEntry {
        let reference = Reference::new(
            self.this.as_ref().and_then(WeakDirEntry::upgrade),
            name.into(),
        );
        if entry.inode_type() == InodeType::Directory {
            DirEntry::new_dir(
                |this| DirNode::new(Inode::new(self.fs.clone(), entry.ino(), Some(this))),
                reference,
            )
        } else {
            DirEntry::new_file(
                FileNode::new(self.pinned(fs, entry.ino())),
                into_vfs_type(entry.inode_type()),
                reference,
            )
        }
    }

    fn lookup_locked(&self, fs: &mut LwExt4Filesystem, name: &str) -> VfsResult<DirEntry> {
        let mut result = fs.lookup(self.ino, name).map_err(into_vfs_err).inspect_err(|err| {
            if *err == VfsError::NotFound {
                self.fs.remember_missing(self.ino, name);
            }
        })?;
        let entry = result.entry();
        Ok(self.create_entry(fs, &entry, name))
    }

    fn update_ctime_locked(&self, fs: &mut LwExt4Filesystem, ino: u32) -> VfsResult<()> {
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
        let mut attr = FileAttr::default();
        fs.get_attr(self.ino, &mut attr).map_err(into_vfs_err)?;
        let mut metadata = Metadata {
            inode: self.ino as _,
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
        };
        if let Some(pending) = self.fs.pending_size(self.ino)
            && pending > metadata.size
        {
            metadata.size = pending;
        }
        self.fs.cache_metadata(self.ino, &metadata);
        Ok(metadata)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        let mut fs = self.fs.lock_for_update();
        self.fs.invalidate_metadata_inode(self.ino);
        fs.update_attrs(self.ino, update.mode.map(|m| m.bits() as u32),
                        update.owner, update.atime, update.mtime)
        .map_err(into_vfs_err)?;
        Ok(())
    }

    fn len(&self) -> VfsResult<u64> {
        Ok(self.metadata()?.size)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        &*self.fs
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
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
    fn read_page(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.fs.read_page(self.ino, buf, offset)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.fs
            .lock()
            .read_at(self.ino, buf, offset)
            .map_err(into_vfs_err)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        let mut fs = self.fs.lock_for_update();
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_pages(self.ino);
        fs.write_at(self.ino, buf, offset)
            .map_err(into_vfs_err)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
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
        self.fs.ensure_len_raw(self.ino, end)
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        let mut fs = self.fs.lock_for_update();
        self.fs.clear_pending_size(self.ino);
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_pages(self.ino);
        fs.set_len(self.ino, len)
            .map_err(into_vfs_err)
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
        let mut reader = fs.read_dir(self.ino, offset).map_err(into_vfs_err)?;
        let mut count = 0;
        while let Some(entry) = reader.current() {
            let name = core::str::from_utf8(entry.name())
                .map_err(|_| VfsError::InvalidData)?
                .to_owned();
            let ino = entry.ino() as u64;
            let node_type = into_vfs_type(entry.inode_type());
            reader.step().map_err(into_vfs_err)?;
            if !sink.accept(&name, ino, node_type, reader.offset()) {
                break;
            }
            count += 1;
        }
        Ok(count)
    }

    fn lookup(&self, name: &str) -> VfsResult<DirEntry> {
        let mut fs = self.fs.lock();
        self.lookup_locked(&mut fs, name)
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
        let (mut fs, absent) = self.fs.lock_for_create(self.ino, name);
        if !absent {
            match fs.lookup(self.ino, name).map_err(into_vfs_err) {
                Ok(_) => return Err(VfsError::AlreadyExists),
                Err(VfsError::NotFound) => {}
                Err(err) => return Err(err),
            }
        }
        let ino = fs
            .create_with_owner(self.ino, name, inode_type, permission.bits() as _, owner)
            .map_err(into_vfs_err)?;
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_metadata_inode(ino);
        self.fs.clear_pending_size(ino);
        self.fs.invalidate_pages(ino);

        let reference = Reference::new(
            self.this.as_ref().and_then(WeakDirEntry::upgrade),
            name.to_owned(),
        );
        Ok(if node_type == NodeType::Directory {
            DirEntry::new_dir(
                |this| DirNode::new(Inode::new(self.fs.clone(), ino, Some(this))),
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
        let mut fs = self.fs.lock_for_update();
        let target_ino = node.inode() as u32;
        fs.link(self.ino, name, target_ino)
            .map_err(into_vfs_err)?;
        self.update_ctime_locked(&mut fs, target_ino)?;
        self.fs.invalidate_metadata_inode(self.ino);
        self.fs.invalidate_metadata_inode(target_ino);
        self.lookup_locked(&mut fs, name)
    }

    fn unlink(&self, name: &str) -> VfsResult<()> {
        let mut unlinked_ino = None;
        let discarded = {
            let mut fs = self.fs.lock_for_update();
            fs.unlink_with(self.ino, name, |child| {
                unlinked_ino = Some(child);
                self.fs.invalidate_pages(child);
            })
            .map_err(into_vfs_err)?;
            self.fs.invalidate_metadata_inode(self.ino);
            if let Some(child) = unlinked_ino {
                self.fs.invalidate_metadata_inode(child);
                let mut attr = FileAttr::default();
                let still_linked = fs.get_attr(child, &mut attr).is_ok() && attr.nlink > 0;
                if !still_linked {
                    self.fs.clear_pending_size(child);
                    self.fs.pop_retained(child)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(shared) = discarded {
            shared.discard_dirty();
        }
        Ok(())
    }

    fn rename(&self, src_name: &str, dst_dir: &DirNode, dst_name: &str) -> VfsResult<()> {
        let dst_dir: Arc<Self> = dst_dir.downcast().map_err(|_| VfsError::InvalidInput)?;
        // Flush any retained dirty caches outside the filesystem lock so an
        // overwritten destination inode cannot keep stale dirty pages.
        for (ino, shared) in self.fs.drain_retained() {
            self.fs.flush_retained_shared(ino, &shared)?;
        }
        let mut fs = self.fs.lock_for_update();
        self.fs.invalidate_all_metadata();
        self.fs.invalidate_namespace_pages();
        fs.rename(self.ino, src_name, dst_dir.ino, dst_name)
            .map_err(into_vfs_err)
    }
}
