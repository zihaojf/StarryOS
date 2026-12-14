use fs_name::{FileName, NameKey};
use hashbrown::{HashTable, hash_table::Entry};

use super::*;

const FIRST: u32 = 1 << 31;

// Keep enumeration cookies after publication. The spelling is shared with
// the pending inode and VFS, but this index outlives either cache entry.
struct NamedInode {
    parent: u32,
    id: u32,
    name: FileName,
}

impl NamedInode {
    #[inline]
    fn hash(&self) -> u64 {
        self.name.key().in_dir(self.parent)
    }

    #[inline]
    fn matches(&self, parent: u32, key: NameKey<'_>) -> bool {
        self.parent == parent && self.name.matches(key)
    }
}

pub(super) enum StagedUnlink {
    Removed(u32),
    Pinned(u32),
    Allocated(u32),
}

// Keep the usual byte storage for partial writes, sparse files and direct
// I/O. An evicted, complete cache can instead donate its existing frames.
/// Private bytes or exclusively owned frames for a delayed regular file.
pub enum Payload<P> {
    Bytes(Vec<u8>),
    Pages { owner: P, len: usize },
}

impl<P: StagedPages> Payload<P> {
    pub fn len(&self) -> usize {
        match self {
            Self::Bytes(data) => data.len(),
            Self::Pages { len, .. } => *len,
        }
    }

    fn charge(&self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::Pages { len, .. } => len.next_multiple_of(P::GRANULARITY),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn chunk(&self, offset: usize) -> &[u8] {
        match self {
            Self::Bytes(data) => &data[offset..],
            Self::Pages { owner, len } => {
                let bytes = owner.chunk(offset);
                assert!(!bytes.is_empty(), "missing staged page");
                &bytes[..bytes.len().min(*len - offset)]
            }
        }
    }

    /// Copy a range wholly within the initialized prefix.
    pub fn read(&self, mut offset: usize, mut out: &mut [u8]) {
        assert!(offset <= self.len() && out.len() <= self.len() - offset);
        while !out.is_empty() {
            let bytes = self.chunk(offset);
            let n = out.len().min(bytes.len());
            out[..n].copy_from_slice(&bytes[..n]);
            out = &mut out[n..];
            offset += n;
        }
    }

    pub(super) fn truncate(&mut self, size: usize) {
        match self {
            Self::Bytes(data) => {
                data.truncate(size);
                data.shrink_to_fit();
            }
            Self::Pages { owner, len } => {
                owner.truncate(size);
                *len = size;
            }
        }
    }

    // Allocate only on a subsequent mutation. A failed reservation must
    // leave the original frames and their byte charge intact.
    fn writable(&mut self, extra: usize) -> Ext4Result<&mut Vec<u8>> {
        if let Self::Bytes(data) = self {
            data.try_reserve_exact(extra)
                .map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
            return Ok(data);
        }
        let len = self.len();
        let mut data = Vec::new();
        data.try_reserve_exact(len + extra)
            .map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
        while data.len() < len {
            data.extend_from_slice(self.chunk(data.len()));
        }
        *self = Self::Bytes(data);
        let Self::Bytes(data) = self else { unreachable!() };
        Ok(data)
    }
}

pub(super) struct Pending<P> {
    parent: u32,
    name: FileName,
    // A staged inode owns its live VFS/writeback pins until publication.
    pub(super) pins: InodePins,
    pub(super) attr: FileAttr,
    pub(super) data: Payload<P>,
    allocated: bool,
    prev: Option<u32>,
    next: Option<u32>,
}

// Keep the large, owning records out of the probing table. Rehashing and
// closing a probe chain move only (inode, slot) pairs. A block is roughly
// one page on 64-bit targets. Keep a bounded warm freelist across batches.
const SLOTS: usize = u16::BITS as usize;

struct NodeBlock<P> {
    records: Vec<Option<Pending<P>>>,
    free: u16,
    next: Option<usize>,
}

pub(super) struct PendingNodes<P> {
    // Monotone virtual ids address a bounded array of slab positions.
    // Keep the full id as a tag: a published readdir cookie may outlive
    // many reuses of its slot. Only displaced, still-live ids need a map.
    recent: Vec<(u32, u32)>,
    displaced: InoMap<u32>,
    len: usize,
    blocks: Vec<NodeBlock<P>>,
    available: Option<usize>,
}

impl<P> PendingNodes<P> {
    fn new(initial: usize) -> Self {
        let count = initial.div_ceil(SLOTS);
        let blocks = (0..count).map(|i| NodeBlock {
            records: (0..SLOTS).map(|_| None).collect(),
            free: u16::MAX,
            next: (i + 1 < count).then_some(i + 1),
        }).collect();
        Self {
            recent: alloc::vec![(0, 0); initial.next_power_of_two()],
            displaced: InoMap::new(),
            len: 0,
            blocks,
            available: Some(0),
        }
    }

    #[inline]
    fn position(&self, id: u32) -> Option<usize> {
        if id < FIRST { return None; }
        let (tag, pos) = self.recent[id as usize & (self.recent.len() - 1)];
        if tag == id {
            Some(pos as usize)
        } else {
            self.displaced.get(id).map(|&pos| pos as usize)
        }
    }

    fn forget(&mut self, id: u32) -> Option<usize> {
        if id < FIRST { return None; }
        let offset = id as usize & (self.recent.len() - 1);
        let entry = &mut self.recent[offset];
        let pos = if entry.0 == id {
            mem::take(entry).1
        } else {
            self.displaced.remove(id)?
        };
        self.len -= 1;
        Some(pos as usize)
    }

    #[inline]
    pub(super) fn get(&self, id: u32) -> Option<&Pending<P>> {
        let pos = self.position(id)?;
        self.blocks[pos / SLOTS].records[pos % SLOTS].as_ref()
    }

    #[inline]
    pub(super) fn get_mut(&mut self, id: u32) -> Option<&mut Pending<P>> {
        let pos = self.position(id)?;
        self.blocks[pos / SLOTS].records[pos % SLOTS].as_mut()
    }

    // Start with the warm slab's capacity (at most 2 KiB of tags). Split
    // each bucket on the new high bit. Older displaced records are still
    // reachable by full id and never have to move.
    #[cold]
    fn grow_recent(&mut self) {
        let old = self.recent.len();
        self.recent.resize(2 * old, (0, 0));
        let (low, high) = self.recent.split_at_mut(old);
        for (entry, dst) in low.iter_mut().zip(high) {
            if entry.0 as usize & old != 0 {
                *dst = mem::take(entry);
            }
        }
    }

    // Delayed ids increase monotonically and never reach u32::MAX.
    fn reserve(&mut self, id: u32) -> &mut Option<Pending<P>> {
        if self.len == self.recent.len() && self.len < 8192 {
            self.grow_recent();
        }
        let block = match self.available {
            Some(i) => i,
            None => {
                let i = self.blocks.len();
                self.blocks.push(NodeBlock { records: Vec::new(), free: u16::MAX, next: None });
                self.available = Some(i);
                i
            }
        };
        let b = &mut self.blocks[block];
        if b.records.is_empty() {
            b.records.resize_with(SLOTS, || None);
        }
        let offset = b.free.trailing_zeros() as usize;
        b.free &= b.free - 1;
        if b.free == 0 {
            self.available = b.next.take();
        }
        debug_assert!(b.records[offset].is_none());
        let slot = id as usize & (self.recent.len() - 1);
        let (old, pos) = self.recent[slot];
        if old != 0 {
            self.displaced.insert(old, pos);
        }
        self.recent[slot] = (id, (block * SLOTS + offset) as u32);
        self.len += 1;
        &mut b.records[offset]
    }

    fn release(&mut self, pos: usize) {
        let block = pos / SLOTS;
        let b = &mut self.blocks[block];
        b.records[pos % SLOTS] = None;
        if b.free == 0 {
            b.next = self.available;
            self.available = Some(block);
        }
        b.free |= 1 << (pos % SLOTS);
        // Keep the first 8192 slots warm. Higher blocks are transient.
        if b.free == u16::MAX && block >= 8192 / SLOTS {
            b.records = Vec::new();
        }
    }
}

#[derive(Default)]
struct Queue {
    oldest: Option<u32>,
    newest: Option<u32>,
}

pub(super) struct Delayed<P> {
    pub(super) next: u32,
    // Each inode belongs to exactly one queue, with the same pair of
    // intrusive links. Only a non-empty payload can relieve byte pressure.
    metadata: Queue,
    payloads: Queue,
    tail: Vec<u8>,
    file_limit: usize,
    pub(super) byte_limit: usize,
    pub(super) nodes: PendingNodes<P>,
    names: HashTable<NamedInode>,
    // Count names, including materialized readdir cookies. Their lifetime
    // ends on unlink/rename, not when a Pending is written back.
    names_per_dir: InoMap<u32>,
    // Keep a stable VFS identity for all aliases until the physical inode is freed.
    pub(super) disk: InoMap<u32>,
    pub(super) visible: InoMap<u32>,
    pub(super) bytes: usize,
    pub(super) unallocated: u32,
}

impl<P: StagedPages> Delayed<P> {
    pub(super) fn new(file_limit: usize, byte_limit: usize) -> Self {
        let initial = file_limit.clamp(1, 256);
        Self {
            next: 0, metadata: Queue::default(), payloads: Queue::default(),
            tail: Vec::new(),
            file_limit: file_limit.max(1), byte_limit: byte_limit.max(1),
            nodes: PendingNodes::new(initial), names: HashTable::with_capacity(initial),
            names_per_dir: InoMap::new(),
            disk: InoMap::new(), visible: InoMap::new(),
            bytes: 0, unallocated: 0,
        }
    }

    fn add_name(&mut self, parent: u32) {
        if let Some(n) = self.names_per_dir.get_mut(parent) {
            *n += 1;
        } else {
            self.names_per_dir.insert(parent, 1);
        }
    }

    fn drop_name(&mut self, parent: u32) {
        let counts = &mut self.names_per_dir;
        let slot = counts.slot(parent).expect("untracked directory name");
        let (_, n) = counts.slots[slot].as_mut().unwrap();
        *n -= 1;
        if *n == 0 {
            counts.remove_at(slot);
        }
    }

    pub(super) fn oldest(&self) -> Option<u32> {
        self.payloads.oldest.or(self.metadata.oldest)
    }

    fn detach(&mut self, has_data: bool, prev: Option<u32>, next: Option<u32>) {
        let queue = if has_data { &mut self.payloads } else { &mut self.metadata };
        if let Some(prev) = prev {
            self.nodes.get_mut(prev).unwrap().next = next;
        } else {
            queue.oldest = next;
        }
        if let Some(next) = next {
            self.nodes.get_mut(next).unwrap().prev = prev;
        } else {
            queue.newest = prev;
        }
    }

    // The record already points back to the former tail. Finish linking
    // without probing the index again for the record we just initialized.
    fn append_tail(&mut self, id: u32, has_data: bool) {
        let queue = if has_data { &mut self.payloads } else { &mut self.metadata };
        if let Some(last) = queue.newest {
            self.nodes.get_mut(last).unwrap().next = Some(id);
        } else {
            queue.oldest = Some(id);
        }
        queue.newest = Some(id);
    }

    // Transition only after a successful resize. On failure the old list
    // and its byte charge remain intact.
    fn relink(&mut self, id: u32, had_data: bool, has_data: bool) {
        let p = self.nodes.get_mut(id).unwrap();
        let (prev, next) = (p.prev, p.next);
        let tail = if has_data { self.payloads.newest } else { self.metadata.newest };
        if tail == Some(id) {
            return;
        }
        p.prev = tail;
        p.next = None;
        self.detach(had_data, prev, next);
        self.append_tail(id, has_data);
    }

    pub(super) fn touch(&mut self, id: u32) {
        if id < FIRST || self.metadata.newest == Some(id) || self.payloads.newest == Some(id) {
            return;
        }
        if let Some(p) = self.nodes.get(id) {
            let has_data = p.data.len() != 0;
            self.relink(id, has_data, has_data);
        }
    }

    pub(super) fn resize(&mut self, id: u32, len: u64) -> bool {
        let Some(p) = self.nodes.get_mut(id) else { return false };
        let old = p.data.len();
        p.attr.size = len;
        if len < old as u64 {
            let charge = p.data.charge();
            p.data.truncate(len as usize);
            self.bytes -= charge - p.data.charge();
            if len == 0 {
                self.relink(id, true, false);
            }
        }
        true
    }

    pub(super) fn remove(&mut self, id: u32) -> Option<InodePins> {
        // Only pins can survive publication. Drop the name and backing in
        // their slot instead of returning a whole Pending through two calls.
        let pos = self.nodes.forget(id)?;
        let p = self.nodes.blocks[pos / SLOTS].records[pos % SLOTS].as_mut().unwrap();
        debug_assert_eq!(p.attr.ino, id);
        let (prev, next) = (p.prev, p.next);
        let bytes = p.data.charge();
        self.bytes -= bytes;
        if !p.allocated { self.unallocated -= 1; }
        let pins = mem::take(&mut p.pins);
        self.nodes.release(pos);
        self.detach(bytes != 0, prev, next);
        Some(pins)
    }
}

impl<H: SystemHal, D: BlockDevice> Ext4Filesystem<H, D> {
    pub(super) fn has_pending_children(&self, parent: u32) -> bool {
        self.delayed.names_per_dir.get(parent).is_some()
    }

    pub fn visible_ino(&self, disk: u32) -> u32 {
        self.delayed.visible.get(disk).copied().unwrap_or(disk)
    }

    pub(super) fn disk_ino(&self, id: u32) -> u32 {
        self.delayed.disk.get(id).copied().unwrap_or(id)
    }

    pub fn pending_name(&self, parent: u32, name: &str) -> Option<u32> {
        self.pending_key(parent, NameKey::new(name))
    }

    pub fn pending_key(&self, parent: u32, key: NameKey<'_>) -> Option<u32> {
        let id = self.delayed.names.find(key.in_dir(parent), |e| e.matches(parent, key))?.id;
        self.delayed.nodes.get(id).map(|_| id)
    }

    /// Fast unlink is safe only before any inode, cache or mapping could
    /// have been created. A miss must not invalidate or remove anything.
    pub fn unlink_ephemeral(&mut self, parent: u32, key: NameKey<'_>) -> bool {
        matches!(self.unlink_staged(parent, key, &mut Some(|_| {}), true),
            Some(StagedUnlink::Removed(_)))
    }

    /// Consume the name entry in place for a closed, never-published file.
    /// If a VFS/writeback pin survives or an allocation must be unwound,
    /// leave the entry and callback intact for the disk-aware unlink path.
    pub(super) fn unlink_staged(
        &mut self, parent: u32, key: NameKey<'_>, invalidate: &mut Option<impl FnOnce(u32)>,
        private_only: bool,
    ) -> Option<StagedUnlink> {
        let entry = self.delayed.names.find_entry(key.in_dir(parent), |e| e.matches(parent, key)).ok()?;
        let id = entry.get().id;
        let node = self.delayed.nodes.get(id)?;
        if private_only && (node.pins.creator.is_none() || node.pins.file.is_some()) {
            return None;
        }
        if node.pins.is_live() {
            return Some(StagedUnlink::Pinned(id));
        }
        if node.allocated {
            return Some(StagedUnlink::Allocated(id));
        }
        invalidate.take().unwrap()(id);
        let _ = entry.remove();
        self.delayed.drop_name(parent);
        // No mutation of the node table since the pin check above.
        let _ = self.delayed.remove(id);
        Some(StagedUnlink::Removed(id))
    }

    /// A materialized entry keeps its enumeration cookie until it is renamed
    /// or removed. Writeback between two getdents calls cannot skip it.
    pub fn has_cookie(&self, parent: u32, id: u32, name: &str) -> bool {
        if self.delayed.names.is_empty() {
            return false;
        }
        let key = NameKey::new(name);
        self.delayed.names.find(key.in_dir(parent), |e| e.id == id && e.matches(parent, key)).is_some()
    }

    pub(super) fn forget_cookie(&mut self, parent: u32, id: u32, key: NameKey<'_>) {
        if let Ok(slot) = self.delayed.names.find_entry(
            key.in_dir(parent), |e| e.id == id && e.matches(parent, key),
        ) {
            let _ = slot.remove();
            self.delayed.drop_name(parent);
        }
    }

    pub fn pending_entries(&self, parent: u32, after: u32) -> Ext4Result<Vec<(u32, &str)>> {
        let mut entries = Vec::new();
        if !self.has_pending_children(parent) {
            return Ok(entries);
        }
        for e in &self.delayed.names {
            if e.parent == parent && e.id > after {
                entries.try_reserve(1).map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
                entries.push((e.id, e.name.as_str()));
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
        // The VFS creation path already verified absence under this same
        // namespace lock. Standalone callers must establish it here.
        match self.lookup(parent, name) {
            Ok(_) => return Err((EEXIST as i32).into()),
            Err(e) if e.code == ENOENT as i32 => {}
            Err(e) => return Err(e),
        }
        self.stage_regular(parent, &NameKey::new(name).owned(), mode, owner, true, |_, attr| attr.clone())
    }

    /// The caller holds the filesystem lock. Only a revalidated directory
    /// snapshot or negative lookup permits skipping the disk lookup.
    /// The delayed id is stable across publication, including unlink while
    /// open. Transfer this pin with all other pins on successful writeback.
    pub fn defer_ephemeral(
        &mut self, parent: u32, name: &FileName, mode: u32, owner: Option<(u32, u32)>,
        absent: bool, generation: &'static core::sync::atomic::AtomicU64,
    ) -> Ext4Result<Option<u32>> {
        self.stage_regular(parent, name, mode, owner, absent, |pins, attr| {
            let ticket = generation.load(core::sync::atomic::Ordering::Relaxed);
            pins.creator = Some((generation, ticket));
            attr.ino
        })
    }

    pub fn defer_regular_node<T: core::any::Any + Send + Sync>(
        &mut self, parent: u32, name: &FileName, mode: u32, owner: Option<(u32, u32)>,
        absent: bool, create: impl FnOnce(u32) -> Arc<T>,
    ) -> Ext4Result<Option<Arc<T>>> {
        self.stage_regular(parent, name, mode, owner, absent, |pins, attr| {
            pins.file_node(|| create(attr.ino))
        })
    }

    fn stage_regular<T>(
        &mut self, parent: u32, name: &FileName, mode: u32, owner: Option<(u32, u32)>,
        absent: bool, publish: impl FnOnce(&mut InodePins, &FileAttr) -> T,
    ) -> Ext4Result<Option<T>> {
        if self.inner.read_only
            || name.as_str().is_empty()
            || name.as_str().len() > 255
            || u32::from_le(self.inner.sb.inodes_count) >= FIRST
            || self.delayed.next == FIRST - 1
        {
            return Ok(None);
        }
        if self.delayed.nodes.len >= self.delayed.file_limit
            && let Some(id) = self.delayed.oldest() {
            self.materialize_for(id, MaterializeReason::FileLimit)?;
        }
        if self.delayed.disk.len() >= self.delayed.file_limit {
            return Ok(None);
        }
        // Acquire the parent handle before borrowing the insertion slot.
        // Look up its disk entry only after rejecting any in-memory collision.
        let directory = if absent { None } else { Some(self.inode_ref(parent)?) };
        let names = &mut self.delayed.names;
        if names.len() == names.capacity() {
            names.try_reserve(1, NamedInode::hash)
                .map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
        }
        let key = name.key();
        let Entry::Vacant(slot) = names.entry(
            key.in_dir(parent), |e| e.matches(parent, key), NamedInode::hash,
        ) else {
            return Err((EEXIST as i32).into());
        };
        if let Some(dir) = directory {
            match dir.lookup(key.text()) {
                Ok(_) => return Err((EEXIST as i32).into()),
                Err(e) if e.code == ENOENT as i32 => {}
                Err(e) => return Err(e),
            }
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
        let mut pins = InodePins::default();
        let result = publish(&mut pins, &attr);
        slot.insert(NamedInode { parent, id, name: name.clone() });
        self.delayed.add_name(parent);
        self.delayed.unallocated += 1;
        *self.delayed.nodes.reserve(id) = Some(Pending {
            parent,
            name: name.clone(),
            attr,
            pins,
            data: Payload::Bytes(Vec::new()),
            allocated: false,
            prev: self.delayed.metadata.newest,
            next: None,
        });
        self.delayed.append_tail(id, false);
        Ok(Some(result))
    }

    /// A metadata-only lookup can be the first observer of a pooled
    /// create. Transfer the first-write claim exactly once to its inode.
    /// An expired weak node is not proof of an empty cache.
    pub fn pristine_ephemeral(&self, id: u32) -> bool {
        self.delayed.nodes.get(id).is_some_and(|p| {
            p.pins.creator.is_some() && p.pins.file.is_none() && !p.allocated
                && p.attr.size == 0 && p.data.is_empty()
        })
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
        self.publish(id, reason, &mut None)
    }

    // Keep the last parent pinned only for a lock-scoped drain. In particular,
    // drop it before flushing the device so its metadata joins the same flush.
    pub(super) fn drain_delayed(&mut self) -> Ext4Result<()> {
        let mut parent = None;
        while let Some(id) = self.delayed.oldest() {
            self.publish(id, MaterializeReason::Other, &mut parent)?;
        }
        Ok(())
    }

    fn publish(
        &mut self, id: u32, reason: MaterializeReason, directory: &mut Option<InodeRef<H>>,
    ) -> Ext4Result<()> {
        let Some(p) = self.delayed.nodes.get(id) else {
            return Ok(());
        };
        let attr = p.attr.clone();
        let retry = p.allocated;
        let mut node = if let Some(&disk) = self.delayed.disk.get(id) {
            self.inode_ref(disk)?
        } else {
            self.reap_orphans()?;
            self.make_space(0)?;
            let node = self.alloc_inode(InodeType::RegularFile)?;
            let disk = node.ino();
            self.delayed.nodes.get_mut(id).unwrap().allocated = true;
            self.delayed.unallocated -= 1;
            self.delayed.disk.insert(id, disk);
            self.delayed.visible.insert(disk, id);
            node
        };
        let disk = node.ino();
        let p = self.delayed.nodes.get(id).unwrap();
        let mut offset = 0;
        while offset < p.data.len() {
            let bytes = p.data.chunk(offset);
            if node.write_inner(bytes, offset as u64, Some(&mut self.delayed.tail))? != bytes.len() {
                return Err((EIO as i32).into());
            }
            offset += bytes.len();
        }
        node.set_len(attr.size)?;
        node.set_mode(attr.mode);
        node.set_owner(attr.uid as _, attr.gid as _);
        node.set_atime(&attr.atime);
        node.set_mtime(&attr.mtime);
        node.set_ctime(&attr.ctime);
        // A fresh name is reserved by delayed.names under this same lock.
        // Rename and link resolve the reservation before changing a name.
        // Only a previous failed publication may already have added the link.
        let parent = p.parent;
        if retry || directory.as_ref().is_some_and(|dir| dir.ino() != parent) {
            *directory = None;
        }
        let linked = if retry {
            let name = p.name.clone();
            match self.lookup(parent, name.as_str()) {
                Ok(mut found) => {
                    if found.entry().ino() != disk {
                        return Err((EEXIST as i32).into());
                    }
                    if node.nlink() == 0 {
                        node.inc_nlink();
                    }
                    true
                }
                Err(e) if e.code == ENOENT as i32 => false,
                Err(e) => return Err(e),
            }
        } else {
            false
        };
        if !linked {
            if directory.is_none() {
                *directory = Some(self.inode_ref(parent)?);
            }
            let p = self.delayed.nodes.get(id).unwrap();
            directory.as_mut().unwrap().add_entry(p.name.as_str(), &mut node)?;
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

    // One tiny resident must not block reclaim of the entire dirty list.
    // Bound foreground work, including with mixed file sizes. Do not evict
    // the writer's own payload while it is extending the file.
    fn reclaim_for(&mut self, writer: u32, extra: usize) -> Ext4Result<bool> {
        let mut directory = None;
        for _ in 0..4 {
            if extra <= self.delayed.byte_limit - self.delayed.bytes {
                return Ok(true);
            }
            let Some(old) = self.delayed.payloads.oldest else { break };
            if old == writer { break; }
            self.publish(old, MaterializeReason::ByteLimit, &mut directory)?;
        }
        Ok(extra <= self.delayed.byte_limit - self.delayed.bytes)
    }

    /// First write and last close can publish without reclaim or I/O. Validate
    /// capacity and identity before consuming the caller's only copy.
    fn stage_empty(
        &mut self, id: u32, len: usize, charge: usize,
        take: impl FnOnce(&mut FileAttr) -> Option<Payload<H::Pages>>,
    ) -> bool {
        if len == 0 || charge > self.delayed.byte_limit - self.delayed.bytes {
            return false;
        }
        let Some(p) = self.delayed.nodes.get_mut(id) else { return false };
        if p.allocated || p.attr.size != 0 || !p.data.is_empty() {
            return false;
        }
        let Some(data) = take(&mut p.attr) else { return false };
        p.data = data;
        p.attr.size = len as u64;
        self.delayed.bytes += charge;
        // The old and new queues are distinct. Prepare both links while
        // we still have the validated record borrowed.
        let prev = mem::replace(&mut p.prev, self.delayed.payloads.newest);
        let next = p.next.take();
        self.delayed.detach(false, prev, next);
        self.delayed.append_tail(id, true);
        true
    }

    /// Commit a sequential write only while the creating description has
    /// exclusive access. The first VFS lookup permanently revokes this path,
    /// even after the weak node expires (its cache may still be retained).
    pub fn write_ephemeral(
        &mut self, id: u32, offset: usize, mut data: Payload<H::Pages>,
    ) -> Result<(), Payload<H::Pages>> {
        let Some(p) = self.delayed.nodes.get_mut(id) else { return Err(data) };
        if p.allocated || p.pins.creator.is_none() || p.pins.file.is_some()
            || p.attr.size != offset as u64 || data.is_empty()
        {
            return Err(data);
        }
        if offset == 0 {
            return self.try_stage_initial(id, data, || true);
        }
        let end = offset + data.len();
        let budget = self.delayed.byte_limit - self.delayed.bytes;
        let unit = H::Pages::GRANULARITY;
        let extra = match (&mut p.data, &mut data) {
            (Payload::Bytes(bytes), Payload::Bytes(more)) if end <= unit / 2 => {
                let extra = more.len();
                if bytes.len() != offset || extra > budget || bytes.try_reserve_exact(extra).is_err() {
                    return Err(data);
                }
                bytes.extend_from_slice(more);
                extra
            }
            (Payload::Pages { owner, len }, Payload::Pages { owner: more, len: n }) => {
                let extra = end.next_multiple_of(unit) - offset.next_multiple_of(unit);
                if *len != offset || extra > budget || !owner.append_run(offset, more, *n) {
                    return Err(data);
                }
                *len = end;
                extra
            }
            // Cross-format writes go through the normal replay path. Neither
            // the existing bytes nor the captured prefix have been consumed.
            _ => return Err(data),
        };
        self.delayed.bytes += extra;
        p.attr.size = end as u64;
        if let Some(now) = H::now() {
            p.attr.mtime = now;
            p.attr.ctime = now;
        }
        Ok(())
    }

    /// Return the initialized data intact if a cache appeared or the inode
    /// was materialized while the writer was copying from userspace.
    pub fn try_stage_initial(
        &mut self, id: u32, data: Payload<H::Pages>, claim: impl FnOnce() -> bool,
    ) -> Result<(), Payload<H::Pages>> {
        let len = data.len();
        let charge = data.charge();
        let mut data = Some(data);
        if self.stage_empty(id, len, charge, |attr| {
            if !claim() {
                return None;
            }
            // Publish size, contents and the write timestamp together. A
            // later close must not overwrite a subsequent utimensat.
            if let Some(now) = H::now() {
                attr.mtime = now;
                attr.ctime = now;
            }
            data.take()
        }) {
            Ok(())
        } else {
            Err(data.unwrap())
        }
    }

    /// Close can donate a cache only after revalidating its exclusivity.
    pub fn try_stage_closed(
        &mut self, id: u32, len: usize, atime: Option<Duration>, mtime: Duration,
        take: impl FnOnce() -> Option<H::Pages>,
    ) -> bool {
        self.stage_empty(id, len, len.next_multiple_of(H::Pages::GRANULARITY), |attr| {
            let owner = take()?;
            if let Some(time) = atime {
                attr.atime = time;
            }
            attr.mtime = mtime;
            attr.ctime = mtime;
            Some(Payload::Pages { owner, len })
        })
    }

    /// Accept an entire new file atomically. Reclaim before taking the
    /// frames, so the existing writeback and retry path remains available.
    pub fn try_stage_pages(&mut self, id: u32, len: usize, take: impl FnOnce() -> H::Pages) -> bool {
        let charge = len.next_multiple_of(H::Pages::GRANULARITY);
        if len == 0 || charge > self.delayed.byte_limit {
            return false;
        }
        let Some(p) = self.delayed.nodes.get_mut(id) else { return false };
        if p.allocated || p.attr.size != 0 || p.data.len() != 0 {
            return false;
        }
        let p = if charge > self.delayed.byte_limit - self.delayed.bytes {
            if !matches!(self.reclaim_for(id, charge), Ok(true)) {
                return false;
            }
            self.delayed.nodes.get_mut(id).unwrap()
        } else {
            p
        };
        p.data = Payload::Pages { owner: take(), len };
        p.attr.size = len as u64;
        self.delayed.bytes += charge;
        self.delayed.relink(id, false, true);
        true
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
            if end > SMALL_BYTES as u64 || end > self.delayed.byte_limit as u64
                || !self.reclaim_for(id, extra)?
            {
                self.materialize_for(id, MaterializeReason::ByteLimit)?;
                return Ok(false);
            }
        }
        let p = self.delayed.nodes.get_mut(id).unwrap();
        let first_data = p.data.len() == 0 && extra != 0;
        let slack = p.data.charge() - p.data.len();
        let data = p.data.writable(extra)?;
        self.delayed.bytes -= slack;
        let start = offset as usize;
        if extra == 0 {
            data[start..end as usize].copy_from_slice(buf);
        } else {
            // Initialize only the sparse gap. The write itself initializes
            // the entire new tail, including a partial last page.
            if start > data.len() {
                data.resize(start, 0);
            }
            let overlap = data.len() - start;
            data[start..].copy_from_slice(&buf[..overlap]);
            data.extend_from_slice(&buf[overlap..]);
            self.delayed.bytes += extra;
        }
        p.attr.size = p.attr.size.max(end);
        if first_data {
            self.delayed.relink(id, false, true);
        }
        Ok(true)
    }
}
