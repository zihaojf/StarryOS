use fs_name::{FileName, NameKey};
use hashbrown::HashTable;

use super::*;

const FIRST: u32 = 1 << 31;

// A published cookie may outlive many reuses of the same slab position.
// Only a full virtual inode id match permits access through this slot.
struct NamedInode {
    id: u32,
    slot: Slot,
    name: FileName,
}

// Empty terminates a probe. Deleted keeps a collision chain reachable
// without moving other names (including long, reference-counted names).
enum Bucket {
    Empty,
    Deleted,
    Live(NamedInode),
}

// Live load <= 1/2, nonempty load <= 3/4. An unsuccessful search always
// stops. A rebuild also purges deleted buckets.
struct DirectoryNames {
    parent: u32,
    len: usize,
    used: usize,
    buckets: Vec<Bucket>,
}

impl DirectoryNames {
    fn new(parent: u32) -> Self {
        Self { parent, len: 0, used: 0, buckets: Vec::new() }
    }

    fn hash(&self) -> u64 {
        Self::parent_hash(self.parent)
    }

    #[inline]
    fn parent_hash(parent: u32) -> u64 {
        u64::from(parent).wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }

    #[inline(always)]
    fn find(&self, key: NameKey<'_>) -> Option<(usize, &NamedInode)> {
        if self.len == 0 { return None; }
        let mask = self.buckets.len() - 1;
        let mut i = key.hash() as usize & mask;
        loop {
            match &self.buckets[i] {
                Bucket::Live(e) if e.name.matches(key) => return Some((i, e)),
                Bucket::Empty => return None,
                _ => i = (i + 1) & mask,
            }
        }
    }

    // The name table owns the only spelling. Publication is cold and
    // resolves it by the original digest plus the full, never reused id.
    fn spelling(&self, hash: u64, id: u32) -> Option<&FileName> {
        let mask = self.buckets.len().checked_sub(1)?;
        let mut i = hash as usize & mask;
        loop {
            match &self.buckets[i] {
                Bucket::Live(e) if e.id == id => return Some(&e.name),
                Bucket::Empty => return None,
                _ => i = (i + 1) & mask,
            }
        }
    }

    // Reserve the whole replacement before moving any names. No fallible
    // operations after this point, even when an entry owns a shared string.
    #[cold]
    fn resize(&mut self, capacity: usize) -> Ext4Result<()> {
        let mut buckets = Vec::new();
        buckets.try_reserve_exact(capacity).map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
        buckets.resize_with(capacity, || Bucket::Empty);
        let mask = capacity - 1;
        for old in self.buckets.drain(..) {
            let Bucket::Live(e) = old else { continue };
            let mut i = e.name.hash() as usize & mask;
            while !matches!(buckets[i], Bucket::Empty) {
                i = (i + 1) & mask;
            }
            buckets[i] = Bucket::Live(e);
        }
        self.buckets = buckets;
        self.used = self.len;
        Ok(())
    }

    fn vacant(&mut self, key: NameKey<'_>) -> Ext4Result<usize> {
        loop {
            let cap = self.buckets.len();
            if cap == 0 {
                self.resize(64)?;
                continue;
            }
            let mut first = None;
            let mut i = key.hash() as usize & (cap - 1);
            loop {
                match &self.buckets[i] {
                    Bucket::Live(e) if e.name.matches(key) => return Err((EEXIST as i32).into()),
                    Bucket::Deleted if first.is_none() => first = Some(i),
                    Bucket::Empty => break,
                    _ => {}
                }
                i = (i + 1) & (cap - 1);
            }
            // Check duplicates before using a deleted slot. A failed disk
            // lookup must not change either counter or consume the slot.
            if self.len == cap / 2 {
                self.resize(cap * 2)?;
            } else if let Some(hole) = first {
                return Ok(hole);
            } else if self.used < cap - cap / 4 {
                return Ok(i);
            } else {
                self.resize(cap)?;
            }
        }
    }

    #[inline(always)]
    fn erase(&mut self, index: usize, warm: bool) {
        let cap = self.buckets.len();
        self.len -= 1;
        // The last bucket of a chain can immediately terminate probes.
        self.buckets[index] = if matches!(self.buckets[(index + 1) & (cap - 1)], Bucket::Empty) {
            self.used -= 1;
            Bucket::Empty
        } else {
            Bucket::Deleted
        };
        if cap > (if warm { 512 } else { 32 }) && self.len == cap / 8 {
            let _ = self.resize(cap / 4);
        }
    }
}

// Keep one working directory inline. Only nonempty other directories are
// indexed. An empty working directory lends its storage to the next batch.
struct Names {
    current: DirectoryNames,
    others: HashTable<DirectoryNames>,
}

impl Names {
    fn new() -> Self {
        Self { current: DirectoryNames::new(0), others: HashTable::new() }
    }

    #[inline]
    fn get(&self, parent: u32) -> Option<&DirectoryNames> {
        if parent == self.current.parent {
            return (self.current.len != 0).then_some(&self.current);
        }
        self.others.find(DirectoryNames::parent_hash(parent), |d| d.parent == parent)
    }

    #[inline(always)]
    fn get_mut(&mut self, parent: u32) -> Option<&mut DirectoryNames> {
        if parent == self.current.parent {
            return (self.current.len != 0).then_some(&mut self.current);
        }
        self.select(parent)
    }

    // Keep repeated edits to the same directory local. Only exchange tables
    // with spare insertion capacity, so an unlink never has to grow others.
    #[inline(never)]
    fn select(&mut self, parent: u32) -> Option<&mut DirectoryNames> {
        let hash = DirectoryNames::parent_hash(parent);
        if self.current.len != 0 && self.others.len() == self.others.capacity() {
            return self.others.find_mut(hash, |d| d.parent == parent);
        }
        let next = self.others.find_entry(hash, |d| d.parent == parent).ok()?.remove().0;
        let prior = mem::replace(&mut self.current, next);
        if prior.len != 0 {
            self.others.insert_unique(prior.hash(), prior, DirectoryNames::hash);
        }
        Some(&mut self.current)
    }

    // The old working directory remains intact on allocation failure.
    // A failed subsequent create can leave only the inline table empty.
    fn for_create(&mut self, parent: u32) -> Ext4Result<&mut DirectoryNames> {
        if parent != self.current.parent {
            // A sequence of populated sibling directories often has a
            // similar fanout. Size only a new table, never an existing one.
            let expected = self.current.len.min(128);
            if self.current.len != 0 {
                self.others.try_reserve(1, DirectoryNames::hash)
                    .map_err(|_| Ext4Error::new(ENOMEM as _, None))?;
                let mut prev = mem::replace(&mut self.current, DirectoryNames::new(parent));
                if prev.buckets.len() > 32 && prev.len <= prev.buckets.len() / 8 {
                    let _ = prev.resize((prev.len * 2).next_power_of_two().max(4));
                }
                self.others.insert_unique(prev.hash(), prev, DirectoryNames::hash);
            }
            let hash = DirectoryNames::parent_hash(parent);
            if let Ok(entry) = self.others.find_entry(hash, |d| d.parent == parent) {
                self.current = entry.remove().0;
            } else {
                self.current.parent = parent;
                if self.current.buckets.is_empty() && expected > 32 {
                    // Bound speculative space to 256 buckets. A failed
                    // reservation leaves vacant() free to try the small table.
                    let _ = self.current.resize((expected * 2).next_power_of_two());
                }
            }
        }
        Ok(&mut self.current)
    }

    #[cold]
    fn remove_empty(&mut self, parent: u32) {
        if self.current.parent != parent {
            let hash = DirectoryNames::parent_hash(parent);
            if let Ok(entry) = self.others.find_entry(hash, |d| d.parent == parent) {
                debug_assert_eq!(entry.get().len, 0);
                let _ = entry.remove();
            }
        }
    }
}

pub(super) enum StagedUnlink<T> {
    Removed(T),
    Pinned(u32),
    Allocated(u32),
}

// Keep the usual byte storage for partial writes, sparse files and direct
// I/O. An evicted, complete cache can instead donate its existing frames.
/// Initialized data for a delayed regular file.
pub enum Payload<P> {
    /// Written zeroes still reserve and publish the full on-disk range.
    Zero(usize),
    Bytes(Vec<u8>),
    Pages { owner: P, len: usize },
}

impl<P: StagedPages> Payload<P> {
    pub fn len(&self) -> usize {
        match self {
            Self::Zero(len) => *len,
            Self::Bytes(data) => data.len(),
            Self::Pages { len, .. } => *len,
        }
    }

    fn charge(&self) -> usize {
        match self {
            Self::Zero(_) => 0,
            Self::Bytes(bytes) => bytes.len(),
            Self::Pages { len, .. } => len.next_multiple_of(P::GRANULARITY),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn chunk(&self, offset: usize) -> &[u8] {
        match self {
            Self::Zero(len) => &[0; 4096][..(*len - offset).min(4096)],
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
            Self::Zero(len) => *len = size,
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
    name_hash: u64,
    dirent_len: u16,
    // A staged inode owns its live VFS/writeback pins until publication.
    pub(super) pins: InodePins,
    pub(super) attr: FileAttr,
    pub(super) data: Payload<P>,
    allocated: bool,
}

#[derive(Default)]
struct Reservations {
    sectors: u64,
    dir_bytes: u64,
}

impl Reservations {
    // Dense files reserve their entire extent, in 512-byte st_blocks units.
    // Small verified zero runs are represented by a logical EOF and no blocks.
    #[inline]
    fn resize(&mut self, attr: &mut FileAttr, size: u64) {
        let mask = attr.block_size - 1;
        let blocks = ((size + mask) & !mask) >> 9;
        self.sectors = self.sectors - attr.blocks + blocks;
        attr.blocks = blocks;
        attr.size = size;
    }

    fn release<P>(&mut self, node: &Pending<P>) {
        self.sectors -= node.attr.blocks;
        self.dir_bytes -= u64::from(node.dirent_len);
    }
}

// A virtual inode keeps its monotone id even after publication. The low
// bits select a stable primary cell. Only simultaneous live generations
// require a map. Published directory cookies may still point at empty or
// reused cells, so every external lookup checks the complete inode id.
const SLOTS: usize = 16;
// Cover a full live population without going through the secondary map.
// Only block descriptors and links are retained as the monotone ID advances.
// Storage for actual records circulates between blocks; keep no more empty
// cells than the old fixed primary table.
const MAX_PRIMARY: usize = 256 * 1024;
const MAX_IDLE_BLOCKS: usize = 8192 / SLOTS;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Slot(u32);

impl Slot {
    #[inline(always)]
    fn link(self) -> usize { self.0 as usize + 2 }
}

// The first two entries are ring heads. The same splice handles both
// queues, including the last record in a queue, without visiting adjacent
// Pending objects. Links contain indices, never pointers into growable Vecs.
#[derive(Clone, Copy, Default)]
struct Links {
    prev: u32,
    next: u32,
}

struct RecordBlock<P> {
    records: Vec<Option<Pending<P>>>,
    // A cookie can outlive an empty block. Never recycle its numeric index.
    live: usize,
}

impl<P> RecordBlock<P> {
    fn new() -> Self {
        Self { records: (0..SLOTS).map(|_| None).collect(), live: 0 }
    }
}

pub(super) struct PendingNodes<P> {
    mask: u32,
    blocks: Vec<RecordBlock<P>>,
    idle: Vec<Vec<Option<Pending<P>>>>,
    links: Vec<Links>,
    overflow: InoMap<Slot>,
    spare: Option<Slot>,
    len: usize,
}

impl<P> PendingNodes<P> {
    fn new(limit: usize) -> Self {
        let primary = limit.clamp(SLOTS, MAX_PRIMARY).next_power_of_two();
        Self {
            mask: primary as u32 - 1,
            blocks: Vec::new(),
            idle: Vec::new(),
            links: alloc::vec![Links::default(), Links { prev: 1, next: 1 }],
            overflow: InoMap::new(),
            spare: None,
            len: 0,
        }
    }

    #[inline(always)]
    fn record(&self, slot: Slot) -> Option<&Pending<P>> {
        let i = slot.0 as usize;
        self.blocks.get(i / SLOTS)?.records.get(i % SLOTS)?.as_ref()
    }

    #[inline]
    fn position(&self, id: u32) -> Option<Slot> {
        if id < FIRST { return None; }
        let slot = Slot(id & self.mask);
        if self.record(slot).is_some_and(|p| p.attr.ino == id) {
            return Some(slot);
        }
        // A newer generation may outlive the primary occupant.
        if self.overflow.len() == 0 { return None; }
        self.overflow.get(id).copied()
    }

    #[inline]
    fn at(&self, slot: Slot) -> &Pending<P> {
        self.record(slot).unwrap()
    }

    #[inline(always)]
    fn cell(&mut self, slot: Slot) -> &mut Option<Pending<P>> {
        let i = slot.0 as usize;
        &mut self.blocks[i / SLOTS].records[i % SLOTS]
    }

    #[inline]
    fn at_mut(&mut self, slot: Slot) -> &mut Pending<P> {
        self.cell(slot).as_mut().unwrap()
    }

    #[inline]
    pub(super) fn get(&self, id: u32) -> Option<&Pending<P>> {
        if id < FIRST { return None; }
        if let Some(p) = self.record(Slot(id & self.mask))
            && p.attr.ino == id
        {
            return Some(p);
        }
        if self.overflow.len() == 0 { return None; }
        self.record(*self.overflow.get(id)?)
    }

    #[inline]
    pub(super) fn get_mut(&mut self, id: u32) -> Option<&mut Pending<P>> {
        let slot = self.position(id)?;
        Some(self.at_mut(slot))
    }

    #[cold]
    fn add_block(&mut self) {
        self.blocks.push(RecordBlock { records: Vec::new(), live: 0 });
        self.links.resize(self.links.len() + SLOTS, Links::default());
    }

    #[cold]
    fn refill(&mut self, pos: usize) {
        let block = &mut self.blocks[pos];
        debug_assert_eq!(block.live, 0);
        debug_assert!(block.records.is_empty());
        block.records = self.idle.pop().unwrap_or_else(|| RecordBlock::new().records);
    }

    #[inline]
    fn release_slot(&mut self, slot: Slot, id: u32) {
        if slot.0 > self.mask {
            self.release_overflow(slot, id);
        }
        let block = &mut self.blocks[slot.0 as usize / SLOTS];
        debug_assert!(block.records[slot.0 as usize % SLOTS].is_none());
        block.live -= 1;
        if block.live == 0 {
            let empty = mem::take(&mut block.records);
            if self.idle.len() < MAX_IDLE_BLOCKS {
                self.idle.push(empty);
            }
        }
    }

    #[inline(never)]
    fn reserve_overflow(&mut self, id: u32) -> Slot {
        if self.spare.is_none() {
            let first = self.blocks.len() * SLOTS;
            self.add_block();
            for i in (first..first + SLOTS).rev() {
                let slot = Slot(i as u32);
                self.links[slot.link()].next = self.spare.map_or(0, |s| s.link() as u32);
                self.spare = Some(slot);
            }
        }
        let slot = self.spare.unwrap();
        let next = self.links[slot.link()].next;
        self.spare = next.checked_sub(2).map(Slot);
        let pos = slot.0 as usize / SLOTS;
        if self.blocks[pos].records.is_empty() {
            self.refill(pos);
        }
        self.overflow.insert(id, slot);
        slot
    }

    #[inline]
    fn reserve(&mut self, id: u32) -> (Slot, &mut Option<Pending<P>>) {
        let mut slot = Slot(id & self.mask);
        // Ids start at FIRST and increase by exactly one. A collision
        // therefore implies the entire primary prefix has been allocated.
        let pos = slot.0 as usize / SLOTS;
        if pos >= self.blocks.len() {
            debug_assert_eq!(pos, self.blocks.len());
            self.add_block();
        }
        if self.blocks[pos].records.is_empty() {
            self.refill(pos);
        } else if self.cell(slot).is_some() {
            slot = self.reserve_overflow(id);
        }
        self.blocks[slot.0 as usize / SLOTS].live += 1;
        self.len += 1;
        (slot, self.cell(slot))
    }

    #[inline(never)]
    fn release_overflow(&mut self, slot: Slot, id: u32) {
        let old = self.overflow.remove(id);
        debug_assert!(old == Some(slot));
        self.links[slot.link()].next = self.spare.map_or(0, |s| s.link() as u32);
        self.spare = Some(slot);
    }

    #[inline]
    fn oldest(&self, data: bool) -> Option<Slot> {
        self.links[data as usize].next.checked_sub(2).map(Slot)
    }

    #[inline(always)]
    fn detach(&mut self, slot: Slot) {
        let Links { prev, next } = self.links[slot.link()];
        self.links[prev as usize].next = next;
        self.links[next as usize].prev = prev;
    }

    #[inline]
    fn append(&mut self, slot: Slot, data: bool) {
        let head = data as usize;
        let prev = self.links[head].prev;
        let i = slot.link();
        self.links[i] = Links { prev, next: head as u32 };
        self.links[prev as usize].next = i as u32;
        self.links[head].prev = i as u32;
    }

    #[inline]
    fn relink(&mut self, slot: Slot, data: bool) {
        if self.links[data as usize].prev == slot.link() as u32 { return; }
        self.detach(slot);
        self.append(slot, data);
    }
}

pub(super) struct Delayed<P> {
    pub(super) next: u32,
    tail: Vec<u8>,
    file_limit: usize,
    pub(super) byte_limit: usize,
    pub(super) nodes: PendingNodes<P>,
    names: Names,
    // Keep a stable VFS identity for all aliases until the physical inode is freed.
    pub(super) disk: InoMap<u32>,
    pub(super) visible: InoMap<u32>,
    pub(super) bytes: usize,
    reserved: Reservations,
    pub(super) unallocated: u32,
}

impl<P: StagedPages> Delayed<P> {
    pub(super) fn new(file_limit: usize, byte_limit: usize) -> Self {
        Self {
            next: 0,
            tail: Vec::new(),
            file_limit: file_limit.max(1), byte_limit: byte_limit.max(1),
            nodes: PendingNodes::new(file_limit), names: Names::new(),
            disk: InoMap::new(), visible: InoMap::new(),
            bytes: 0, reserved: Reservations::default(), unallocated: 0,
        }
    }

    #[inline]
    fn available_bytes(&self) -> usize {
        let extra = self.nodes.len.saturating_sub(DELAYED_BASE_FILES);
        let meta = extra.saturating_mul(DELAYED_EXTRA_INODE_BYTES);
        self.byte_limit.saturating_sub(self.bytes).saturating_sub(meta)
    }

    pub(super) fn oldest(&self) -> Option<u32> {
        self.nodes.oldest(true).or_else(|| self.nodes.oldest(false))
            .map(|slot| self.nodes.at(slot).attr.ino)
    }

    pub(super) fn touch(&mut self, id: u32) {
        let Some(slot) = self.nodes.position(id) else { return };
        let has_data = self.nodes.at(slot).data.charge() != 0;
        self.nodes.relink(slot, has_data);
    }

    // Release a cell in place. Clearing the Option is also the primary
    // inverse-index invalidation. The only second lookup is for overflow.
    // Publication keeps the name cookie; unlink erases it before recycle.
    #[inline(always)]
    fn retire(&mut self, slot: Slot, id: u32, bytes: usize, allocated: bool) {
        self.nodes.detach(slot);
        self.nodes.release_slot(slot, id);
        self.nodes.len -= 1;
        self.bytes -= bytes;
        if !allocated { self.unallocated -= 1; }
    }

    pub(super) fn remove(&mut self, id: u32) -> Option<InodePins> {
        let slot = self.nodes.position(id)?;
        let cell = self.nodes.cell(slot);
        let p = cell.as_mut()?;
        debug_assert_eq!(p.attr.ino, id);
        let pins = mem::take(&mut p.pins);
        let (bytes, allocated) = (p.data.charge(), p.allocated);
        self.reserved.release(p);
        *cell = None;
        self.retire(slot, id, bytes, allocated);
        Some(pins)
    }

    // The name table, inode identity, queues and owner transfer all change
    // under the mount lock. No callback or mutation until the record is
    // proved live, unallocated and free of external references.
    #[inline(always)]
    fn unlink_name<T>(
        &mut self, parent: u32, key: NameKey<'_>, private_only: bool,
        extract: impl FnOnce(&mut Pending<P>, bool) -> T,
    ) -> Option<StagedUnlink<T>> {
        let warm = parent == self.names.current.parent;
        let dir = self.names.get_mut(parent)?;
        let (index, entry) = dir.find(key)?;
        let (id, slot) = (entry.id, entry.slot);
        let pos = slot.0 as usize;
        // A published cookie can refer to a trimmed or reused block.
        let cell = self.nodes.blocks[pos / SLOTS].records.get_mut(pos % SLOTS)?;
        let node = cell.as_mut()?;
        if node.attr.ino != id { return None; }
        if private_only && (node.pins.creator.is_none() || node.pins.file.is_some()) {
            return None;
        }
        if node.pins.is_live() {
            return Some(StagedUnlink::Pinned(id));
        }
        if node.allocated {
            return Some(StagedUnlink::Allocated(id));
        }
        let bytes = node.data.charge();
        self.reserved.release(node);
        let result = extract(node, dir.len == 1);
        *cell = None;
        dir.erase(index, warm);
        if dir.len == 0 && !warm {
            self.names.remove_empty(parent);
        }
        self.retire(slot, id, bytes, false);
        Some(StagedUnlink::Removed(result))
    }
}

impl<H: SystemHal, D: BlockDevice> Ext4Filesystem<H, D> {
    #[inline]
    pub(super) fn free_blocks(&self) -> u64 {
        let sb = &self.inner.sb;
        let free = (u64::from(u32::from_le(sb.free_blocks_count_hi)) << 32)
            | u64::from(u32::from_le(sb.free_blocks_count_lo));
        let staged = self.delayed.reserved.sectors >> (1 + u32::from_le(sb.log_block_size));
        free.saturating_sub(self.reserved + staged)
    }

    // Directory blocks are shared. Allow for half-full split blocks and
    // one partial block per parent until the names are actually linked.
    #[inline]
    pub(super) fn low_space(&self, needed: u64) -> bool {
        let delayed = &self.delayed;
        let parents = (delayed.names.others.len() + 1).min(delayed.nodes.len);
        self.free_blocks() < needed + parents as u64 + self.blocks_for(2 * delayed.reserved.dir_bytes)
    }

    #[inline]
    fn check_growth(&self, old: u64, end: u64) -> Ext4Result<()> {
        if end > old {
            let extra = self.blocks_for(end) - self.blocks_for(old);
            if extra != 0 && self.low_space(extra) {
                return Err((ENOSPC as i32).into());
            }
        }
        Ok(())
    }

    // Return the old size so ensure_len only invalidates caches on growth.
    pub(super) fn resize_staged(
        &mut self, id: u32, len: u64, grow_only: bool,
    ) -> Ext4Result<Option<u64>> {
        let Some(slot) = self.delayed.nodes.position(id) else { return Ok(None) };
        let old = self.delayed.nodes.at(slot).attr.size;
        let hole = old != 0 && self.delayed.nodes.at(slot).attr.blocks == 0;
        // An explicit equal-size set_len also implements mode-0 fallocate.
        // In that case reserve real blocks even if EOF need not change.
        if (len <= old && grow_only) || (len == old && !hole) {
            return Ok(Some(old));
        }
        if !hole || len > old {
            self.check_growth(if hole { 0 } else { old }, len)?;
        }
        let p = self.delayed.nodes.at_mut(slot);
        if hole && len < old {
            p.attr.size = len;
        } else {
            self.delayed.reserved.resize(&mut p.attr, len);
        }
        if len < p.data.len() as u64 {
            let charge = p.data.charge();
            p.data.truncate(len as usize);
            self.delayed.bytes -= charge - p.data.charge();
            if len == 0 {
                self.delayed.nodes.relink(slot, false);
            }
        }
        Ok(Some(old))
    }

    pub(super) fn has_pending_children(&self, parent: u32) -> bool {
        self.delayed.names.get(parent).is_some()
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
        let (_, name) = self.delayed.names.get(parent)?.find(key)?;
        let p = self.delayed.nodes.record(name.slot)?;
        (p.attr.ino == name.id).then_some(name.id)
    }

    /// Transfer a closed private file directly to the mount's retirement
    /// batch. The caller publishes the directory change before disposing
    /// of a completed batch. A failed claim leaves both owners untouched.
    #[inline(always)]
    pub fn retire_ephemeral(
        &mut self, parent: u32, key: NameKey<'_>,
        retire: impl FnOnce(&mut H::Retired, &mut Payload<H::Pages>, bool),
    ) -> bool {
        let batch = &mut self.retired;
        matches!(
            self.delayed.unlink_name(parent, key, true, |p, last| {
                retire(batch, &mut p.data, last);
            }),
            Some(StagedUnlink::Removed(()))
        )
    }

    /// Exchange an exclusively staged payload to the caller's empty buffer.
    /// On failure neither object changes. The caller owns the extracted data
    /// and can destroy it in place after releasing both namespace locks.
    pub fn take_ephemeral(
        &mut self, parent: u32, key: NameKey<'_>, out: &mut Payload<H::Pages>,
    ) -> bool {
        matches!(
            self.delayed.unlink_name(parent, key, true, |p, _| {
                // Move only the active owner. Swapping whole enums can copy
                // every byte of both inactive variants on strict-alignment CPUs.
                *out = mem::replace(&mut p.data, Payload::Bytes(Vec::new()));
            }),
            Some(StagedUnlink::Removed(()))
        )
    }

    pub fn unlink_ephemeral(&mut self, parent: u32, key: NameKey<'_>) -> bool {
        self.take_ephemeral(parent, key, &mut Payload::Bytes(Vec::new()))
    }

    /// Ordinary unlink invalidates cached aliases only after checking pins.
    pub(super) fn unlink_staged(
        &mut self, parent: u32, key: NameKey<'_>, invalidate: &mut Option<impl FnOnce(u32)>,
    ) -> Option<StagedUnlink<u32>> {
        self.delayed.unlink_name(parent, key, false, |p, _| {
            let id = p.attr.ino;
            invalidate.take().unwrap()(id);
            id
        })
    }

    /// A materialized entry keeps its enumeration cookie until it is renamed
    /// or removed. Writeback between two getdents calls cannot skip it.
    pub fn has_cookie(&self, parent: u32, id: u32, name: &str) -> bool {
        let Some(dir) = self.delayed.names.get(parent) else { return false };
        dir.find(NameKey::new(name)).is_some_and(|(_, e)| e.id == id)
    }

    pub(super) fn forget_cookie(&mut self, parent: u32, id: u32, key: NameKey<'_>) {
        let names = &mut self.delayed.names;
        let warm = parent == names.current.parent;
        let Some(dir) = names.get_mut(parent) else { return };
        if let Some((index, e)) = dir.find(key)
            && e.id == id
        {
            dir.erase(index, warm);
            if dir.len == 0 {
                names.remove_empty(parent);
            }
        }
    }

    pub fn pending_entries(&self, parent: u32, after: u32) -> Ext4Result<Vec<(u32, &str)>> {
        let mut entries = Vec::new();
        let Some(dir) = self.delayed.names.get(parent) else { return Ok(entries) };
        for bucket in &dir.buckets {
            let Bucket::Live(e) = bucket else { continue };
            if e.id > after {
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
        // A new staged name can consume the last blocks on paper even
        // when the directory already has room. Let direct creation use
        // the actual directory layout and settle pending reservations.
        if self.low_space(4) {
            return Ok(None);
        }
        // The extra record releases its byte allowance on removal. At the
        // limit one eviction pays for one insertion, even for an empty file.
        let live = self.delayed.nodes.len;
        let low_budget = live >= DELAYED_BASE_FILES
            && self.delayed.available_bytes() < DELAYED_EXTRA_INODE_BYTES;
        if (live >= self.delayed.file_limit || low_budget)
            && let Some(id) = self.delayed.oldest() {
            self.materialize_for(id, MaterializeReason::FileLimit)?;
        }
        if self.delayed.disk.len() >= self.delayed.file_limit {
            return Ok(None);
        }
        // Acquire the parent handle before borrowing the insertion slot.
        // Look up its disk entry only after rejecting any in-memory collision.
        let directory = if absent { None } else { Some(self.inode_ref(parent)?) };
        let names = self.delayed.names.for_create(parent)?;
        let key = name.key();
        let index = names.vacant(key)?;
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
        let (position, record) = self.delayed.nodes.reserve(id);
        // ext4_dir_entry_2 has an eight-byte header and four-byte alignment.
        let dirent_len = (8 + name.as_str().len() as u16).next_multiple_of(4);
        self.delayed.reserved.dir_bytes += u64::from(dirent_len);
        *record = Some(Pending {
            parent,
            name_hash: name.hash(),
            dirent_len,
            attr,
            pins,
            data: Payload::Bytes(Vec::new()),
            allocated: false,
        });
        if matches!(names.buckets[index], Bucket::Empty) {
            names.used += 1;
        }
        names.buckets[index] = Bucket::Live(NamedInode { id, slot: position, name: name.clone() });
        names.len += 1;
        self.delayed.unallocated += 1;
        self.delayed.nodes.append(position, false);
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
            self.make_pending_space(0)?;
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
        // A zero-only file needs a directory entry and an inode but no data
        // blocks. Never discard an existing mapping on a publication retry.
        let hole = attr.blocks == 0 && matches!(p.data, Payload::Zero(n) if n as u64 == attr.size)
            && node.blocks_count() == 0;
        let mut offset = 0;
        while !hole && offset < p.data.len() {
            let bytes = p.data.chunk(offset);
            if node.write_inner(bytes, offset as u64, Some(&mut self.delayed.tail))? != bytes.len() {
                return Err((EIO as i32).into());
            }
            offset += bytes.len();
        }
        if hole {
            node.set_hole_len(attr.size);
        } else {
            node.set_len(attr.size)?;
        }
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
            let name = self.delayed.names.get(parent)
                .and_then(|dir| dir.spelling(p.name_hash, id))
                .ok_or_else(|| Ext4Error::new(EIO as _, None))?.clone();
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
            let name = self.delayed.names.get(parent)
                .and_then(|dir| dir.spelling(p.name_hash, id))
                .ok_or_else(|| Ext4Error::new(EIO as _, None))?;
            directory.as_mut().unwrap().add_entry(name.as_str(), &mut node)?;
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
            if extra <= self.delayed.available_bytes() {
                return Ok(true);
            }
            let Some(slot) = self.delayed.nodes.oldest(true) else { break };
            let old = self.delayed.nodes.at(slot).attr.ino;
            if old == writer { break; }
            self.publish(old, MaterializeReason::ByteLimit, &mut directory)?;
        }
        Ok(extra <= self.delayed.available_bytes())
    }

    /// A cache may already have reserved the length. Validate capacity and
    /// identity before consuming the caller's only copy. Only eviction can
    /// reclaim space here; first write and last close must not start I/O.
    fn stage_empty(
        &mut self, id: u32, len: usize, charge: usize, reclaim: bool,
        take: impl FnOnce(&mut Pending<H::Pages>) -> Option<Payload<H::Pages>>,
    ) -> bool {
        if len == 0 || charge > self.delayed.byte_limit {
            return false;
        }
        let Some(slot) = self.delayed.nodes.position(id) else { return false };
        let p = self.delayed.nodes.at(slot);
        // A nonempty initial payload can have zero charge only for
        // Payload::Zero. Bound the cost of a later dense conversion.
        let hole = charge == 0 && len <= SMALL_BYTES && p.attr.size == 0;
        if p.allocated || !p.data.is_empty() || p.attr.size > len as u64
            || (!hole && self.check_growth(p.attr.size, len as u64).is_err())
        {
            return false;
        }
        if charge > self.delayed.available_bytes()
            && (!reclaim || !matches!(self.reclaim_for(id, charge), Ok(true)))
        {
            return false;
        }
        let p = self.delayed.nodes.at_mut(slot);
        let Some(data) = take(p) else { return false };
        p.data = data;
        if hole {
            debug_assert!(matches!(p.data, Payload::Zero(_)));
            p.attr.size = len as u64;
        } else {
            self.delayed.reserved.resize(&mut p.attr, len as u64);
        }
        self.delayed.bytes += charge;
        self.delayed.nodes.relink(slot, charge != 0);
        true
    }

    /// Commit a sequential write only while the creating description has
    /// exclusive access. The first VFS lookup permanently revokes this path,
    /// even after the weak node expires (its cache may still be retained).
    pub fn write_ephemeral(
        &mut self, id: u32, offset: usize, mut data: Payload<H::Pages>,
    ) -> Result<(), Payload<H::Pages>> {
        if offset == 0 {
            return self.stage_initial(id, data, |pins| pins.creator.is_some() && pins.file.is_none());
        }
        let Some(slot) = self.delayed.nodes.position(id) else { return Err(data) };
        let p = self.delayed.nodes.at(slot);
        let Some(end) = offset.checked_add(data.len()) else { return Err(data) };
        let hole = p.attr.blocks == 0 && end <= SMALL_BYTES
            && matches!((&p.data, &data), (Payload::Zero(_), Payload::Zero(_)));
        let reserved = if p.attr.blocks == 0 { 0 } else { offset as u64 };
        if p.allocated || p.pins.creator.is_none() || p.pins.file.is_some()
            || p.attr.size != offset as u64 || data.is_empty()
            || (!hole && self.check_growth(reserved, end as u64).is_err())
        {
            return Err(data);
        }
        let budget = self.delayed.available_bytes();
        let p = self.delayed.nodes.at_mut(slot);
        let unit = H::Pages::GRANULARITY;
        let extra = match (&mut p.data, &mut data) {
            (Payload::Zero(len), Payload::Zero(_)) if *len == offset => {
                *len = end;
                0
            }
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
        if hole {
            p.attr.size = end as u64;
        } else {
            self.delayed.reserved.resize(&mut p.attr, end as u64);
        }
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
        self.stage_initial(id, data, |_| claim())
    }

    fn stage_initial(
        &mut self, id: u32, data: Payload<H::Pages>, claim: impl FnOnce(&InodePins) -> bool,
    ) -> Result<(), Payload<H::Pages>> {
        let len = data.len();
        let charge = data.charge();
        let mut data = Some(data);
        if self.stage_empty(id, len, charge, false, |p| {
            if p.attr.size != 0 || !claim(&p.pins) {
                return None;
            }
            let attr = &mut p.attr;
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
        self.stage_empty(id, len, len.next_multiple_of(H::Pages::GRANULARITY), false, |p| {
            let owner = take()?;
            let attr = &mut p.attr;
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
        self.stage_empty(id, len, charge, true, |_| Some(Payload::Pages { owner: take(), len }))
    }

    pub(super) fn stage_write(&mut self, id: u32, buf: &[u8], offset: u64) -> Ext4Result<bool> {
        self.delayed.touch(id);
        let Some(p) = self.delayed.nodes.get(id) else {
            return Ok(false);
        };
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(Ext4Error::new(EFBIG as _, None))?;
        // A partial overwrite inside a hole does not extend EOF, but the
        // private representation will still need the entire dense prefix.
        let final_size = p.attr.size.max(end);
        let reserved = if p.attr.blocks == 0 { 0 } else { p.attr.size };
        self.check_growth(reserved, final_size)?;
        // Mutation converts any representation to private bytes. Charge
        // the resulting allocation, including the previous zero prefix.
        let len = p.data.len();
        let charge = p.data.charge();
        let new_charge = len.max(end as usize);
        let required = new_charge.saturating_sub(charge);
        let available = self.delayed.available_bytes();
        if new_charge > self.delayed.byte_limit || required > available {
            if end > SMALL_BYTES as u64 || end > self.delayed.byte_limit as u64
                || !self.reclaim_for(id, required)?
            {
                self.materialize_for(id, MaterializeReason::ByteLimit)?;
                return Ok(false);
            }
        }
        let slot = self.delayed.nodes.position(id).unwrap();
        let p = self.delayed.nodes.at_mut(slot);
        let extra = new_charge - len;
        let data = p.data.writable(extra)?;
        self.delayed.bytes = self.delayed.bytes - charge + new_charge;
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
        }
        if final_size > reserved {
            self.delayed.reserved.resize(&mut p.attr, final_size);
        }
        if charge == 0 && new_charge != 0 {
            self.delayed.nodes.relink(slot, true);
        }
        Ok(true)
    }
}
