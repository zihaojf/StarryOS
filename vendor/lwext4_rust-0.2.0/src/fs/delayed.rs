use alloc::collections::BTreeMap;

use super::*;

const FIRST: u32 = 1 << 31;
const LIMIT: usize = 8192;
const BYTES: usize = 64 << 20;

pub(super) struct Pending {
    pub(super) parent: u32,
    pub(super) name: Arc<str>,
    pub(super) attr: FileAttr,
    pub(super) data: Vec<u8>,
    allocated: bool,
    prev: Option<u32>,
    next: Option<u32>,
}

#[derive(Default)]
pub(super) struct Delayed {
    pub(super) next: u32,
    oldest: Option<u32>,
    newest: Option<u32>,
    by_parent: BTreeMap<(u32, u32), Arc<str>>,
    pub(super) nodes: InoMap<Pending>,
    pub(super) names: BTreeMap<u32, BTreeMap<Arc<str>, u32>>,
    // Keep a stable VFS identity for all aliases until the physical inode is freed.
    pub(super) disk: InoMap<u32>,
    pub(super) visible: InoMap<u32>,
    pub(super) bytes: usize,
    pub(super) unallocated: u32,
}

impl Delayed {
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

    pub(super) fn remove(&mut self, id: u32) {
        if let Some(p) = self.nodes.remove(id) {
            self.detach(id, p.prev, p.next);

            self.bytes -= p.data.len();
            if !p.allocated { self.unallocated -= 1; }
            let dir = self.names.get_mut(&p.parent).unwrap();
            dir.remove(&p.name);
            if dir.is_empty() {
                self.names.remove(&p.parent);
            }
        }
    }
}

impl<H: SystemHal, D: BlockDevice> Ext4Filesystem<H, D> {
    pub fn visible_ino(&self, disk: u32) -> u32 {
        self.delayed.visible.get(disk).copied().unwrap_or(disk)
    }

    pub(super) fn disk_ino(&self, id: u32) -> u32 {
        self.delayed.disk.get(id).copied().unwrap_or(id)
    }

    pub fn pending_name(&self, parent: u32, name: &str) -> Option<u32> {
        self.delayed.names.get(&parent)?.get(name).copied()
    }

    /// A materialized entry keeps its enumeration cookie until it is renamed
    /// or removed. Writeback between two getdents calls cannot skip it.
    pub fn has_cookie(&self, parent: u32, id: u32, name: &str) -> bool {
        self.delayed
            .by_parent
            .get(&(parent, id))
            .is_some_and(|n| n.as_ref() == name)
    }

    pub(super) fn forget_cookie(&mut self, parent: u32, id: u32, name: &str) {
        if self.has_cookie(parent, id, name) {
            self.delayed.by_parent.remove(&(parent, id));
        }
    }

    pub fn pending_entries(&self, parent: u32, after: u32) -> impl Iterator<Item = (u32, &str)> {
        use core::ops::Bound::{Excluded, Included};
        self.delayed
            .by_parent
            .range((Excluded((parent, after)), Included((parent, u32::MAX))))
            .map(|(&(_, id), name)| (id, name.as_ref()))
    }

    pub fn defer_regular(
        &mut self,
        parent: u32,
        name: &str,
        mode: u32,
        owner: Option<(u32, u32)>,
    ) -> Ext4Result<Option<FileAttr>> {
        if self.inner.read_only
            || name.is_empty()
            || name.len() > 255
            || u32::from_le(self.inner.sb.inodes_count) >= FIRST
            || self.delayed.next == FIRST - 1
        {
            return Ok(None);
        }
        if self.pending_name(parent, name).is_some() {
            return Err((EEXIST as i32).into());
        }
        if self.delayed.nodes.len() >= LIMIT {
            for _ in 0..32 {
                if let Some(id) = self.delayed.oldest {
                    self.materialize(id)?;
                }
            }
        }
        // Bound long-lived virtual-to-disk aliases independently of pending data.
        if self.delayed.disk.len() >= LIMIT {
            return Ok(None);
        }
        if self.delayed.unallocated >= u32::from_le(self.inner.sb.free_inodes_count) {
            return Err((ENOSPC as i32).into());
        }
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
        let name: Arc<str> = Arc::from(name);
        self.delayed
            .names
            .entry(parent)
            .or_default()
            .insert(name.clone(), id);
        self.delayed.unallocated += 1;
        self.delayed.nodes.insert(
            id,
            Pending {
                parent,
                name: name.clone(),
                attr: attr.clone(),
                data: Vec::new(),
                allocated:false,
                prev: None,
                next: None,
            },
        );
        self.delayed.by_parent.insert((parent, id), name);
        self.delayed.touch(id);
        Ok(Some(attr))
    }

    pub fn materialize(&mut self, id: u32) -> Ext4Result<()> {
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
        self.delayed.remove(id);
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
        if end > BYTES as u64 || (end > SMALL_BYTES as u64 && extra > BYTES - self.delayed.bytes) {
            self.materialize(id)?;
            return Ok(false);
        }
        while extra > BYTES - self.delayed.bytes {
            let victim = self
                .delayed
                .oldest
                .expect("pending write has a recency entry");
            self.materialize(victim)?;
            if victim == id {
                return Ok(false);
            }
        }
        let p = self.delayed.nodes.get_mut(id).unwrap();
        p.data
            .try_reserve_exact(extra)
            .map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
        if extra != 0 {
            p.data.resize(end as usize, 0);
            self.delayed.bytes += extra;
        }
        p.data[offset as usize..end as usize].copy_from_slice(buf);
        p.attr.size = p.attr.size.max(end);
        Ok(true)
    }
}
