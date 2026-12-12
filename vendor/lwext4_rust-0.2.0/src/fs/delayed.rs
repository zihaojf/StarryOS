use core::{hash::{Hash, Hasher}, ops::Deref};
use hashbrown::{Equivalent, HashMap};

use super::*;

const FIRST: u32 = 1 << 31;
#[derive(Clone, Eq, PartialEq)]
enum Name {
    Inline { len: u8, bytes: [u8; 15] },
    Long(Arc<str>),
}

impl From<&str> for Name {
    fn from(name: &str) -> Self {
        if name.len() > 15 { return Self::Long(Arc::from(name)); }
        let mut bytes = [0; 15];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        Self::Inline { len: name.len() as u8, bytes }
    }
}

impl Deref for Name {
    type Target = str;
    fn deref(&self) -> &str {
        match self {
            // Copied verbatim from a str in From<&str>.
            Self::Inline { len, bytes } => unsafe {
                core::str::from_utf8_unchecked(&bytes[..usize::from(*len)])
            },
            Self::Long(name) => name,
        }
    }
}

impl Hash for Name {
    fn hash<S: Hasher>(&self, state: &mut S) { self.deref().hash(state); }
}

#[derive(Hash)]
struct Lookup<'a>(u32, &'a str);

impl Equivalent<(u32, Name)> for Lookup<'_> {
    fn equivalent(&self, key: &(u32, Name)) -> bool {
        self.0 == key.0 && self.1 == key.1.deref()
    }
}

pub(super) enum StagedUnlink {
    Removed(u32),
    Pinned(u32),
    Allocated(u32),
}

pub(super) struct Pending {
    parent: u32,
    name: Name,
    // A staged inode owns its live VFS/writeback pins until publication.
    pub(super) pins: InodePins,
    pub(super) attr: FileAttr,
    pub(super) data: Vec<u8>,
    allocated: bool,
    prev: Option<u32>,
    next: Option<u32>,
}

#[derive(Default)]
pub(super) struct Delayed {
    pub(super) next: u32,
    pub(super) oldest: Option<u32>,
    newest: Option<u32>,
    file_limit: usize,
    pub(super) byte_limit: usize,
    pub(super) nodes: InoMap<Pending>,
    names: HashMap<(u32, Name), u32>,
    // Keep a stable VFS identity for all aliases until the physical inode is freed.
    pub(super) disk: InoMap<u32>,
    pub(super) visible: InoMap<u32>,
    pub(super) bytes: usize,
    pub(super) unallocated: u32,
}

impl Delayed {
    pub(super) fn new(file_limit: usize, byte_limit: usize) -> Self {
        Self { file_limit: file_limit.max(1), byte_limit: byte_limit.max(1), ..Self::default() }
    }

    fn detach(&mut self, id: u32, prev: Option<u32>, next: Option<u32>) {
        if let Some(prev) = prev {
            self.nodes.get_mut(prev).unwrap().next = next;
        } else if self.oldest == Some(id) {
            self.oldest = next;
        }
        if let Some(next) = next {
            self.nodes.get_mut(next).unwrap().prev = prev;
        } else if self.newest == Some(id) {
            self.newest = prev;
        }
    }

    pub(super) fn touch(&mut self, id: u32) {
        if id < FIRST || self.newest == Some(id) {
            return;
        }
        let Some(p) = self.nodes.get(id) else {
            return;
        };
        self.detach(id, p.prev, p.next);
        if let Some(last) = self.newest {
            self.nodes.get_mut(last).unwrap().next = Some(id);
        } else {
            self.oldest = Some(id);
        }
        let p = self.nodes.get_mut(id).unwrap();
        p.prev = self.newest;
        p.next = None;
        self.newest = Some(id);
    }

    pub(super) fn remove(&mut self, id: u32) -> Option<InodePins> {
        if let Some(p) = self.nodes.remove(id) {
            self.detach(id, p.prev, p.next);

            self.bytes -= p.data.len();
            if !p.allocated { self.unallocated -= 1; }
            return Some(p.pins);
        }
        None
    }
}

impl<H: SystemHal, D: BlockDevice> Ext4Filesystem<H, D> {
    pub(super) fn has_pending_children(&self, parent: u32) -> bool {
        self.delayed.names.keys().any(|key| key.0 == parent)
    }

    pub fn visible_ino(&self, disk: u32) -> u32 {
        self.delayed.visible.get(disk).copied().unwrap_or(disk)
    }

    pub(super) fn disk_ino(&self, id: u32) -> u32 {
        self.delayed.disk.get(id).copied().unwrap_or(id)
    }

    pub fn pending_name(&self, parent: u32, name: &str) -> Option<u32> {
        let id = *self.delayed.names.get(&Lookup(parent, name))?;
        self.delayed.nodes.get(id).map(|_| id)
    }

    /// Consume the name entry in place for a closed, never-published file.
    /// If a VFS/writeback pin survives or an allocation must be unwound,
    /// leave the entry and callback intact for the disk-aware unlink path.
    pub(super) fn unlink_staged(
        &mut self, parent: u32, name: &str, invalidate: &mut Option<impl FnOnce(u32)>,
    ) -> Option<StagedUnlink> {
        let hashbrown::hash_map::EntryRef::Occupied(entry) =
            self.delayed.names.entry_ref(&Lookup(parent, name))
        else {
            return None;
        };
        let id = *entry.get();
        let node = self.delayed.nodes.get(id)?;
        if node.pins.is_live() {
            return Some(StagedUnlink::Pinned(id));
        }
        if node.allocated {
            return Some(StagedUnlink::Allocated(id));
        }
        invalidate.take().unwrap()(id);
        entry.remove();
        let _ = self.delayed.remove(id);
        Some(StagedUnlink::Removed(id))
    }

    /// A materialized entry keeps its enumeration cookie until it is renamed
    /// or removed. Writeback between two getdents calls cannot skip it.
    pub fn has_cookie(&self, parent: u32, id: u32, name: &str) -> bool {
        self.delayed.names.get(&Lookup(parent, name)) == Some(&id)
    }

    pub(super) fn forget_cookie(&mut self, parent: u32, id: u32, name: &str) {
        if let hashbrown::hash_map::EntryRef::Occupied(entry) =
            self.delayed.names.entry_ref(&Lookup(parent, name))
            && *entry.get() == id
        {
            entry.remove();
        }
    }

    pub fn pending_entries(&self, parent: u32, after: u32) -> Ext4Result<Vec<(u32, &str)>> {
        let mut entries = Vec::new();
        for ((dir, name), &id) in &self.delayed.names {
            if *dir == parent && id > after {
                entries.try_reserve(1).map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
                entries.push((id, name.deref()));
            }
        }
        entries.sort_unstable_by_key(|&(id, _)| id);
        Ok(entries)
    }

    pub fn defer_regular(
        &mut self,
        parent: u32,
        name: &str,
        mode: u32,
        owner: Option<(u32, u32)>,
    ) -> Ext4Result<Option<FileAttr>> {
        if self.pending_name(parent, name).is_some() {
            return Err((EEXIST as i32).into());
        }
        self.stage_regular(parent, name, mode, owner, |_, attr| attr.clone())
    }

    /// The caller has checked the namespace under this filesystem's lock.
    /// Construct the VFS node while inserting its staged inode, without a
    /// second inode-table lookup or a copy of FileAttr.
    pub fn defer_regular_node<T: core::any::Any + Send + Sync>(
        &mut self, parent: u32, name: &str, mode: u32, owner: Option<(u32, u32)>,
        create: impl FnOnce(u32) -> Arc<T>,
    ) -> Ext4Result<Option<Arc<T>>> {
        self.stage_regular(parent, name, mode, owner, |pins, attr| {
            pins.file_node(|| create(attr.ino))
        })
    }

    fn stage_regular<T>(
        &mut self, parent: u32, name: &str, mode: u32, owner: Option<(u32, u32)>,
        publish: impl FnOnce(&mut InodePins, &FileAttr) -> T,
    ) -> Ext4Result<Option<T>> {
        if self.inner.read_only
            || name.is_empty()
            || name.len() > 255
            || u32::from_le(self.inner.sb.inodes_count) >= FIRST
            || self.delayed.next == FIRST - 1
        {
            return Ok(None);
        }
        if self.delayed.nodes.len() >= self.delayed.file_limit
            && let Some(id) = self.delayed.oldest {
            self.materialize_for(id, MaterializeReason::FileLimit)?;
        }
        if self.delayed.disk.len() >= self.delayed.file_limit {
            return Ok(None);
        }
        if self.delayed.unallocated >= u32::from_le(self.inner.sb.free_inodes_count) {
            return Err((ENOSPC as i32).into());
        }
        self.delayed.names.try_reserve(1)
            .map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
        let name = Name::from(name);
        let hashbrown::hash_map::Entry::Vacant(slot) =
            self.delayed.names.entry((parent, name.clone()))
        else {
            return Err((EEXIST as i32).into());
        };
        let id = FIRST + self.delayed.next;
        self.delayed.next += 1;
        let now = H::now().unwrap_or_default();
        let (uid, gid) = owner.unwrap_or_default();
        let attr = FileAttr {
            ino: id,
            nlink: 1,
            mode: 0o100000 | (mode & 0o7777),
            node_type: InodeType::RegularFile,
            uid,
            gid,
            block_size: get_block_size(&self.inner.sb) as _,
            atime: now,
            mtime: now,
            ctime: now,
            ..Default::default()
        };
        let mut pins = InodePins::default();
        let result = publish(&mut pins, &attr);
        slot.insert(id);
        self.delayed.unallocated += 1;
        self.delayed.nodes.insert(
            id,
            Pending {
                parent,
                name,
                attr,
                pins,
                data: Vec::new(),
                allocated:false,
                prev: self.delayed.newest,
                next: None,
            },
        );
        if let Some(last) = self.delayed.newest {
            self.delayed.nodes.get_mut(last).unwrap().next = Some(id);
        } else {
            self.delayed.oldest = Some(id);
        }
        self.delayed.newest = Some(id);
        Ok(Some(result))
    }

    /// Borrow authoritative metadata until the inode is published to disk.
    pub fn staged_attr(&mut self, ino: u32) -> Option<&FileAttr> {
        self.delayed.touch(ino);
        self.delayed.nodes.get(ino).map(|p| &p.attr)
    }

    pub fn materialize(&mut self, id: u32) -> Ext4Result<()> {
        self.materialize_for(id, MaterializeReason::Other)
    }

    pub(super) fn materialize_for(&mut self, id: u32, reason: MaterializeReason) -> Ext4Result<()> {
        let Some(p) = self.delayed.nodes.get(id) else {
            return Ok(());
        };
        let attr = p.attr.clone();
        let disk = if let Some(&disk) = self.delayed.disk.get(id) {
            disk
        } else {
            self.reap_orphans()?;
            self.make_space(0)?;
            let node = self.alloc_inode(InodeType::RegularFile)?;
            let disk = node.ino();
            self.delayed.nodes.get_mut(id).unwrap().allocated = true;
            self.delayed.unallocated -= 1;
            self.delayed.disk.insert(id, disk);
            self.delayed.visible.insert(disk, id);
            disk
        };
        // A retry after a short write continues against the same disk inode.
        let mut node = self.inode_ref(disk)?;
        let p = self.delayed.nodes.get(id).unwrap();
        if !p.data.is_empty() && node.write_at(&p.data, 0)? != p.data.len() {
            return Err((EIO as i32).into());
        }
        node.set_len(attr.size)?;
        node.set_mode(attr.mode);
        node.set_owner(attr.uid as _, attr.gid as _);
        node.set_atime(&attr.atime);
        node.set_mtime(&attr.mtime);
        node.set_ctime(&attr.ctime);
        let (parent, name) = (p.parent, p.name.clone());
        // Publish the directory entry last. A failed device write may already
        // have installed it; recheck before adding it a second time on retry.
        match self.lookup(parent, &name) {
            Ok(mut found) => {
                if found.entry().ino() != disk {
                    return Err((EEXIST as i32).into());
                }
                if node.nlink() == 0 {
                    node.inc_nlink();
                }
            }
            Err(err) if err.code == ENOENT as i32 => {
                self.inode_ref(parent)?.add_entry(&name, &mut node)?
            }
            Err(err) => return Err(err),
        }
        // No fallible work after the move. A failed materialization keeps
        // both the staged entry and its pins intact for retry.
        if let Some(pins) = self.delayed.remove(id)
            && pins.is_live()
        {
            self.publish_pins(id, pins);
        }
        H::inode_materialized(reason);
        Ok(())
    }

    pub(super) fn materialize_name(&mut self, parent: u32, name: &str) -> Ext4Result<()> {
        if let Some(id) = self.pending_name(parent, name) {
            self.materialize(id)?;
        }
        Ok(())
    }

    pub(super) fn stage_write(&mut self, id: u32, buf: &[u8], offset: u64) -> Ext4Result<bool> {
        self.delayed.touch(id);
        let Some(p) = self.delayed.nodes.get(id) else {
            return Ok(false);
        };
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(Ext4Error::new(EFBIG as _, None))?;
        let extra = (end as usize).saturating_sub(p.data.len());
        let available = self.delayed.byte_limit - self.delayed.bytes;
        if end > self.delayed.byte_limit as u64 || extra > available {
            // A byte shortage must not materialize a run of empty inodes.
            // Evict one old payload only if it can cover the entire deficit;
            // otherwise send this write to its own backing inode.
            let deficit = extra.saturating_sub(available);
            let victim = self.delayed.oldest.filter(|&old| {
                end <= SMALL_BYTES as u64 && end <= self.delayed.byte_limit as u64
                    && self.delayed.nodes.get(old).is_some_and(|p| p.data.len() >= deficit)
            }).unwrap_or(id);
            self.materialize_for(victim, MaterializeReason::ByteLimit)?;
            if victim == id { return Ok(false); }
        }
        let p = self.delayed.nodes.get_mut(id).unwrap();
        p.data
            .try_reserve_exact(extra)
            .map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
        let start = offset as usize;
        if extra == 0 {
            p.data[start..end as usize].copy_from_slice(buf);
        } else {
            // Initialize only the sparse gap. The write itself initializes
            // the entire new tail, including a partial last page.
            if start > p.data.len() {
                p.data.resize(start, 0);
            }
            let overlap = p.data.len() - start;
            p.data[start..].copy_from_slice(&buf[..overlap]);
            p.data.extend_from_slice(&buf[overlap..]);
            self.delayed.bytes += extra;
        }
        p.attr.size = p.attr.size.max(end);
        Ok(true)
    }
}
