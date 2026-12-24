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

impl Drop for DirectoryNames {
    fn drop(&mut self) {
        if self.len == 0 {
            // SAFETY: when `len == 0`, every bucket is `Empty` or `Deleted`,
            // neither of which holds a `NamedInode` or requires drop glue.
            unsafe {
                self.buckets.set_len(0);
            }
        }
    }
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
    fn find_short(&self, len: u8, word: u64, hash: u64) -> Option<(usize, &NamedInode)> {
        let cap = self.buckets.len();
        debug_assert!(cap.is_power_of_two());
        let mask = cap - 1;
        let mut i = hash as usize & mask;
        loop {
            // SAFETY: `cap` is a non-zero power of two and `i <= mask < cap`.
            match unsafe { self.buckets.get_unchecked(i) } {
                Bucket::Live(e) if e.name.matches_short(len, word, hash) => return Some((i, e)),
                Bucket::Empty => return None,
                _ => i = (i + 1) & mask,
            }
        }
    }

    #[inline(always)]
    fn find(&self, key: NameKey<'_>) -> Option<(usize, &NamedInode)> {
        if self.len == 0 { return None; }
        let cap = self.buckets.len();
        debug_assert!(cap.is_power_of_two());
        let mask = cap - 1;
        let mut i = key.hash() as usize & mask;
        loop {
            // SAFETY: `cap` is a non-zero power of two and `i <= mask < cap`.
            match unsafe { self.buckets.get_unchecked(i) } {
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

    // Probe an existing table only. Never reuse a tombstone until the
    // terminating empty bucket proves there is no later duplicate.
    #[inline(always)]
    fn resident_vacancy_short(&self, len: u8, word: u64, hash: u64) -> Option<usize> {
        let cap = self.buckets.len();
        if self.len >= cap / 2 { return None; }
        debug_assert!(cap.is_power_of_two());
        let mask = cap - 1;
        let mut first = None;
        let mut i = hash as usize & mask;
        for _ in 0..8 {
            // SAFETY: `cap` is a non-zero power of two and `i <= mask < cap`.
            match unsafe { self.buckets.get_unchecked(i) } {
                Bucket::Live(e) if e.name.matches_short(len, word, hash) => return None,
                Bucket::Deleted if first.is_none() => first = Some(i),
                Bucket::Empty => return first.or((self.used < cap - cap / 4).then_some(i)),
                _ => {}
            }
            i = (i + 1) & mask;
        }
        None
    }

    #[inline(always)]
    fn resident_vacancy(&self, key: NameKey<'_>) -> Option<usize> {
        let cap = self.buckets.len();
        if self.len >= cap / 2 { return None; }
        debug_assert!(cap.is_power_of_two());
        let mask = cap - 1;
        let mut first = None;
        let mut i = key.hash() as usize & mask;
        for _ in 0..8 {
            // SAFETY: `cap` is a non-zero power of two and `i <= mask < cap`.
            match unsafe { self.buckets.get_unchecked(i) } {
                Bucket::Live(e) if e.name.matches(key) => return None,
                Bucket::Deleted if first.is_none() => first = Some(i),
                Bucket::Empty => return first.or((self.used < cap - cap / 4).then_some(i)),
                _ => {}
            }
            i = (i + 1) & mask;
        }
        None
    }

    fn vacant(&mut self, key: NameKey<'_>) -> Ext4Result<usize> {
        loop {
            let cap = self.buckets.len();
            if cap == 0 {
                self.resize(512)?;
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
    fn erase_short_no_shrink(&mut self, index: usize) {
        let cap = self.buckets.len();
        self.len -= 1;
        // SAFETY: `cap` is a non-zero power of two and `index < cap`.
        let next_empty = matches!(unsafe { self.buckets.get_unchecked((index + 1) & (cap - 1)) }, Bucket::Empty);
        let replacement = if next_empty {
            self.used -= 1;
            Bucket::Empty
        } else {
            Bucket::Deleted
        };
        // Caller proved `e.name` is `Text::Short`, which has no heap drop glue.
        let old = mem::replace(unsafe { self.buckets.get_unchecked_mut(index) }, replacement);
        mem::forget(old);
    }

    #[inline(always)]
    fn maybe_shrink(&mut self) {
        let cap = self.buckets.len();
        if cap > 16384 && self.len <= cap / 8 {
            let _ = self.resize(cap / 4);
        }
    }

    #[inline(always)]
    fn erase(&mut self, index: usize, warm: bool) {
        let cap = self.buckets.len();
        self.len -= 1;
        // The last bucket of a chain can immediately terminate probes.
        let replacement = if matches!(self.buckets[(index + 1) & (cap - 1)], Bucket::Empty) {
            self.used -= 1;
            Bucket::Empty
        } else {
            Bucket::Deleted
        };
        let old = mem::replace(&mut self.buckets[index], replacement);
        if matches!(&old, Bucket::Live(e) if e.name.is_shared()) {
            drop(old);
        } else {
            mem::forget(old);
        }
        if cap > (if warm { 4096 } else { 32 }) && self.len == cap / 8 {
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
            data.try_reserve(extra)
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
    // The on-disk size extension allocates even the zero-filled prefix.
    // Keep the reservation in the same 512-byte units as st_blocks.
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
const SLOTS: usize = 64;
const MAX_PRIMARY: usize = 8192;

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
    // Only overflow blocks need a population count for trimming.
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
    unsafe fn cell_unchecked(&mut self, slot: Slot) -> &mut Option<Pending<P>> {
        let i = slot.0 as usize;
        unsafe {
            self.blocks
                .get_unchecked_mut(i / SLOTS)
                .records
                .get_unchecked_mut(i % SLOTS)
        }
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
        self.blocks.push(RecordBlock::new());
        self.links.resize(self.links.len() + SLOTS, Links::default());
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
        let block = &mut self.blocks[slot.0 as usize / SLOTS];
        if block.records.is_empty() {
            block.records.resize_with(SLOTS, || None);
        }
        block.live += 1;
        self.overflow.insert(id, slot);
        slot
    }

    #[inline(always)]
    fn reserve(&mut self, id: u32) -> (Slot, &mut Option<Pending<P>>) {
        let mut slot = Slot(id & self.mask);
        // Ids start at FIRST and increase by exactly one. A collision
        // therefore implies the entire primary prefix has been allocated.
        if slot.0 as usize / SLOTS >= self.blocks.len() {
            self.add_block();
        } else if self.cell(slot).is_some() {
            slot = self.reserve_overflow(id);
        }
        self.len += 1;
        (slot, self.cell(slot))
    }

    #[inline(never)]
    fn release_overflow(&mut self, slot: Slot, id: u32) {
        let old = self.overflow.remove(id);
        debug_assert!(old == Some(slot));
        self.links[slot.link()].next = self.spare.map_or(0, |s| s.link() as u32);
        self.spare = Some(slot);
        let block = &mut self.blocks[slot.0 as usize / SLOTS];
        block.live -= 1;
        if block.live == 0 {
            block.records = Vec::new();
        }
    }

    #[inline]
    fn oldest(&self, data: bool) -> Option<Slot> {
        self.links[data as usize].next.checked_sub(2).map(Slot)
    }

    #[inline(always)]
    unsafe fn detach_unchecked(&mut self, slot: Slot) {
        let Links { prev, next } = unsafe { *self.links.get_unchecked(slot.link()) };
        unsafe {
            self.links.get_unchecked_mut(prev as usize).next = next;
            self.links.get_unchecked_mut(next as usize).prev = prev;
        }
    }

    #[inline(always)]
    fn detach(&mut self, slot: Slot) {
        let Links { prev, next } = self.links[slot.link()];
        self.links[prev as usize].next = next;
        self.links[next as usize].prev = prev;
    }

    #[inline(always)]
    fn append(&mut self, slot: Slot, data: bool) {
        let head = data as usize;
        let i = slot.link();
        // SAFETY: `head < 2`, `i < self.links.len()`, and `prev` is a valid ring link.
        unsafe {
            let prev = self.links.get_unchecked(head).prev;
            *self.links.get_unchecked_mut(i) = Links { prev, next: head as u32 };
            self.links.get_unchecked_mut(prev as usize).next = i as u32;
            self.links.get_unchecked_mut(head).prev = i as u32;
        }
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
        if slot.0 > self.nodes.mask {
            self.nodes.release_overflow(slot, id);
        }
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
        // A published cookie can refer to a trimmed overflow block.
        let cell = self.nodes.blocks[pos / SLOTS].records.get_mut(pos % SLOTS)?;
        let node = cell.as_mut()?;
        if node.attr.ino != id { return None; }
        if private_only && (node.pins.creator.is_none() || node.pins.file.is_some()) {
            return None;
        }
        let (bytes, result) = if private_only
            && matches!(node.data, Payload::Zero(_))
            && node.pins.writeback.ptr_eq(&Weak::new())
        {
            // A private zero prefix has neither a data owner nor a VFS node.
            // An *empty* writeback Weak is required, not just an expired pin.
            let (generation, ticket) = node.pins.creator?;
            if generation.load(core::sync::atomic::Ordering::Relaxed) == ticket {
                return Some(StagedUnlink::Pinned(id));
            }
            if node.allocated {
                return Some(StagedUnlink::Allocated(id));
            }
            self.reserved.release(node);
            let result = extract(node, dir.len == 1);
            // Only the immutable creator ticket and plain metadata remain.
            // An extractor may have replaced the payload; in that case keep
            // the normal destructor. The name is still owned by the bucket.
            if matches!(node.data, Payload::Zero(_))
                && node.pins.file.is_none() && node.pins.writeback.ptr_eq(&Weak::new())
            {
                mem::forget(cell.take());
            } else {
                *cell = None;
            }
            (0, result)
        } else {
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
            (bytes, result)
        };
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

    /// Extend only inside the last reserved block. Equivalent to
    /// resize_staged when neither the block count nor the payload changes.
    #[inline]
    pub fn try_fill_reserved_tail(
        &mut self, id: u32, old: u64, end: u64, fill: impl FnOnce() -> bool,
    ) -> bool {
        if end <= old || end > self.delayed.byte_limit as u64 {
            return false;
        }
        let Some(p) = self.delayed.nodes.get_mut(id) else {
            return self.extend_pending(self.disk_ino(id), Some(old), end, fill);
        };
        if p.allocated || p.attr.size != old || end > p.attr.blocks * 512 {
            return false;
        }
        if !fill() { return false; }
        p.attr.size = end;
        true
    }

    /// Extend a pending inode after a nonblocking new-page fill. The
    /// mount lock protects both the free-space check and reservation.
    #[inline]
    pub fn try_fill_staged_page(
        &mut self, id: u32, old: u64, end: u64, fill: impl FnOnce() -> bool,
    ) -> bool {
        if end <= old || end > self.delayed.byte_limit as u64
            || self.check_growth(old, end).is_err()
        {
            return false;
        }
        let Some(p) = self.delayed.nodes.get_mut(id) else {
            return self.extend_pending(self.disk_ino(id), Some(old), end, fill);
        };
        if p.allocated || p.attr.size != old || p.data.len() as u64 > old {
            return false;
        }
        // No operation after a successful fill can allocate or fail.
        if !fill() { return false; }
        self.delayed.reserved.resize(&mut p.attr, end);
        true
    }

    // Return the old size so ensure_len only invalidates caches on growth.
    pub(super) fn resize_staged(
        &mut self, id: u32, len: u64, grow_only: bool,
    ) -> Ext4Result<Option<u64>> {
        let Some(slot) = self.delayed.nodes.position(id) else { return Ok(None) };
        let old = self.delayed.nodes.at(slot).attr.size;
        if len == old || (len < old && grow_only) {
            return Ok(Some(old));
        }
        self.check_growth(old, len)?;
        let p = self.delayed.nodes.at_mut(slot);
        self.delayed.reserved.resize(&mut p.attr, len);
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

    /// Ultra-fast short-name retirement for pinned unlink bursts.
    /// Check whether `names.current` is currently focused on `parent` with at least 2 entries.
    #[inline(always)]
    pub fn can_unlink_burst(&self, parent: u32) -> bool {
        let dir = &self.delayed.names.current;
        dir.parent == parent && dir.len > 1
    }

    /// Commit deferred counts and optional table shrink at the end of an `UnlinkBurst`.
    #[inline]
    pub fn finish_unlink_burst(&mut self, removed: usize) {
        if removed != 0 {
            self.delayed.nodes.len -= removed;
            self.delayed.unallocated -= removed as u32;
            self.delayed.names.current.maybe_shrink();
        }
    }

    /// Leaf-function burst unlink: caller already verified `dir.parent == parent`
    /// once on burst entry and calls `finish_unlink_burst(removed)` on drop.
    #[inline(always)]
    pub fn try_retire_private_zero_short(
        &mut self, len: u8, word: u64, hash: u64,
    ) -> Option<()> {
        let d = &mut self.delayed;
        let dir = &mut d.names.current;
        if dir.len <= 1 { return None; }
        let (index, entry) = dir.find_short(len, word, hash)?;
        let (id, slot) = (entry.id, entry.slot);
        if slot.0 > d.nodes.mask { return None; }
        // SAFETY: `slot.0 <= mask` and every live entry in `dir` belongs to an
        // already-allocated primary block and links range.
        let cell = unsafe { d.nodes.cell_unchecked(slot) };
        let node = cell.as_ref()?;
        let creator_live = matches!(
            node.pins.creator,
            Some((generation, ticket))
                if generation.load(core::sync::atomic::Ordering::Relaxed) == ticket
        );
        if node.attr.ino != id || node.allocated || node.pins.file.is_some()
            || !matches!(node.data, Payload::Zero(_))
            || !node.pins.writeback.ptr_eq(&Weak::new())
            || creator_live
        {
            return None;
        }
        d.reserved.release(node);
        // SAFETY: `node` has been verified unallocated, creator-only, zero
        // payload, and empty writeback Weak — no drop glue needed.
        unsafe { core::ptr::write(cell, None) };
        dir.erase_short_no_shrink(index);
        unsafe { d.nodes.detach_unchecked(slot) };
        Some(())
    }

    /// Retire a closed, ownerless zero run without invoking a storage
    /// callback. Never take the last name: it may have to drain owners
    /// left in the mount's retirement batch by earlier unlinks.
    #[inline(always)]
    pub fn try_retire_private_zero(&mut self, parent: u32, key: NameKey<'_>) -> Option<()> {
        let d = &mut self.delayed;
        let dir = &mut d.names.current;
        if dir.parent != parent || dir.len <= 1 { return None; }
        let (index, entry) = dir.find(key)?;
        let (id, slot) = (entry.id, entry.slot);
        // A cookie can outlive its inode or refer to trimmed overflow storage.
        if slot.0 > d.nodes.mask { return None; }
        let cell = d.nodes.cell(slot);
        let node = cell.as_ref()?;
        let creator_live = matches!(
            node.pins.creator,
            Some((generation, ticket))
                if generation.load(core::sync::atomic::Ordering::Relaxed) == ticket
        );
        if node.attr.ino != id || node.allocated || node.pins.file.is_some()
            || !matches!(node.data, Payload::Zero(_))
            || !node.pins.writeback.ptr_eq(&Weak::new())
            || creator_live
        {
            return None;
        }
        // Same ownership proof as unlink_name, with no intervening extractor.
        d.reserved.release(node);
        mem::forget(cell.take());
        dir.erase(index, true);
        d.retire(slot, id, 0, false);
        Some(())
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
        self.stage_regular::<_, false>(parent, &NameKey::new(name).owned(), mode, owner, true, |_, attr| attr.clone())
    }

    /// The caller holds the filesystem lock. Only a revalidated directory
    /// snapshot or negative lookup permits skipping the disk lookup.
    /// The delayed id is stable across publication, including unlink while
    /// open. Transfer this pin with all other pins on successful writeback.
    pub fn defer_ephemeral(
        &mut self, parent: u32, name: &FileName, mode: u32, owner: Option<(u32, u32)>,
        absent: bool, generation: &'static core::sync::atomic::AtomicU64,
    ) -> Ext4Result<Option<u32>> {
        self.stage_regular::<_, false>(parent, name, mode, owner, absent, |pins, attr| {
            let ticket = generation.load(core::sync::atomic::Ordering::Relaxed);
            pins.creator = Some((generation, ticket));
            attr.ino
        })
    }

    pub fn defer_regular_node<T: core::any::Any + Send + Sync>(
        &mut self, parent: u32, name: &FileName, mode: u32, owner: Option<(u32, u32)>,
        absent: bool, create: impl FnOnce(u32) -> Arc<T>,
    ) -> Ext4Result<Option<Arc<T>>> {
        self.stage_regular::<_, false>(parent, name, mode, owner, absent, |pins, attr| {
            pins.file_node(|| create(attr.ino))
        })
    }

    /// The caller revalidated the snapshot under the filesystem lock.
    /// A miss cannot allocate, publish a name, or consume a generation.
    #[inline(always)]
    pub fn burst_now(&self) -> core::time::Duration {
        H::now().unwrap_or_default()
    }

    /// Burst-mode create for short (`<= 8` byte) ASCII names in an already-verified
    /// resident directory. Leaves `pins.creator = None` until materialized on exit.
    #[inline(always)]
    pub fn try_stage_burst_short(
        &mut self,
        parent: u32,
        len: u8,
        word: u64,
        hash: u64,
        mode: u32,
        gid: u32,
        now: core::time::Duration,
    ) -> Option<u32> {
        if self.inner.read_only
            || len == 0
            || u32::from_le(self.inner.sb.inodes_count) >= FIRST
            || self.delayed.next == FIRST - 1
            || self.low_space(4)
            || self.delayed.disk.len() >= self.delayed.file_limit
            || self.delayed.unallocated >= u32::from_le(self.inner.sb.free_inodes_count)
        {
            return None;
        }
        let nodes = &self.delayed.nodes;
        let resident_slot = ((FIRST + self.delayed.next) & nodes.mask) as usize;
        if nodes.len >= self.delayed.file_limit
            || !nodes.blocks.get(resident_slot / SLOTS)
                .and_then(|b| b.records.get(resident_slot % SLOTS))
                .is_some_and(Option::is_none)
        {
            return None;
        }
        let names = &mut self.delayed.names.current;
        if names.parent != parent {
            return None;
        }
        let index = names.resident_vacancy_short(len, word, hash)?;
        let id = FIRST + self.delayed.next;
        self.delayed.next += 1;
        let attr = FileAttr {
            ino: id,
            nlink: 1,
            mode: 0o100000 | (mode & 0o7777),
            node_type: InodeType::RegularFile,
            uid: 0,
            gid,
            block_size: get_block_size(&self.inner.sb) as _,
            atime: now,
            mtime: now,
            ctime: now,
            ..Default::default()
        };
        let position = Slot(resident_slot as u32);
        self.delayed.nodes.len += 1;
        let dirent_len = (8 + len as u16).next_multiple_of(4);
        self.delayed.reserved.dir_bytes += u64::from(dirent_len);
        // SAFETY: `resident_slot` was verified in-bounds and `None` above.
        unsafe {
            let record = self.delayed.nodes.blocks
                .get_unchecked_mut(resident_slot / SLOTS)
                .records
                .get_unchecked_mut(resident_slot % SLOTS);
            core::ptr::write(
                record,
                Some(Pending {
                    parent,
                    name_hash: hash,
                    dirent_len,
                    attr,
                    pins: InodePins::default(),
                    data: Payload::Zero(0),
                    allocated: false,
                }),
            );
            let bucket = names.buckets.get_unchecked_mut(index);
            if matches!(bucket, Bucket::Empty) {
                names.used += 1;
            }
            core::ptr::write(
                bucket,
                Bucket::Live(NamedInode {
                    id,
                    slot: position,
                    name: FileName::from_short(len, word, hash),
                }),
            );
        }
        names.len += 1;
        self.delayed.unallocated += 1;
        self.delayed.nodes.append(position, false);
        Some(id)
    }

    /// Burst-mode zero-fill append for the currently open burst file.
    #[inline(always)]
    pub fn try_append_burst_zeroes(
        &mut self,
        id: u32,
        offset: usize,
        len: usize,
        now: core::time::Duration,
    ) -> bool {
        let Some(end) = offset.checked_add(len) else { return false };
        if len == 0 || self.check_growth(offset as u64, end as u64).is_err() {
            return false;
        }
        let delayed = &mut self.delayed;
        let Some(slot) = delayed.nodes.position(id) else { return false };
        let p = delayed.nodes.at_mut(slot);
        if p.allocated || p.pins.file.is_some() || p.attr.size != offset as u64 {
            return false;
        }
        let Payload::Zero(prefix) = &mut p.data else { return false };
        if *prefix != offset {
            return false;
        }
        *prefix = end;
        delayed.reserved.resize(&mut p.attr, end as u64);
        p.attr.mtime = now;
        p.attr.ctime = now;
        true
    }

    /// Attach a creator generation ticket when materializing an open burst file on exit.
    #[inline]
    pub fn attach_burst_creator(
        &mut self,
        id: u32,
        generation: &'static core::sync::atomic::AtomicU64,
    ) {
        if let Some(slot) = self.delayed.nodes.position(id) {
            let ticket = generation.load(core::sync::atomic::Ordering::Relaxed);
            self.delayed.nodes.at_mut(slot).pins.creator = Some((generation, ticket));
        }
    }

    pub fn try_defer_ephemeral(
        &mut self, parent: u32, name: &FileName, mode: u32, gid: u32,
        generation: &'static core::sync::atomic::AtomicU64,
    ) -> Option<u32> {
        self.stage_regular::<_, true>(parent, name, mode, Some((0, gid)), true, |pins, attr| {
            let ticket = generation.load(core::sync::atomic::Ordering::Relaxed);
            pins.creator = Some((generation, ticket));
            attr.ino
        }).ok().flatten()
    }

    fn stage_regular<T, const RESIDENT: bool>(
        &mut self, parent: u32, name: &FileName, mode: u32, owner: Option<(u32, u32)>,
        absent: bool, publish: impl FnOnce(&mut InodePins, &FileAttr) -> T,
    ) -> Ext4Result<Option<T>> {
        let name_len = name.len();
        if self.inner.read_only
            || name_len == 0
            || name_len > 255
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
        let resident_slot = if RESIDENT {
            let nodes = &self.delayed.nodes;
            let n = ((FIRST + self.delayed.next) & nodes.mask) as usize;
            // reserve() can grow the slab or allocate an overflow slot.
            // No intervening edit is possible while borrowing &mut self.
            if !absent || nodes.len >= self.delayed.file_limit
                || !nodes.blocks.get(n / SLOTS)
                    .and_then(|b| b.records.get(n % SLOTS)).is_some_and(Option::is_none)
            {
                return Ok(None);
            }
            n
        } else {
            if self.delayed.nodes.len >= self.delayed.file_limit
                && let Some(id) = self.delayed.oldest() {
                self.materialize_for(id, MaterializeReason::FileLimit)?;
            }
            0
        };
        if self.delayed.disk.len() >= self.delayed.file_limit {
            return Ok(None);
        }
        // Acquire the parent handle before borrowing the insertion slot.
        // Look up its disk entry only after rejecting any in-memory collision.
        let directory = if absent { None } else { Some(self.inode_ref(parent)?) };
        let key = name.key();
        let (names, index) = if RESIDENT {
            let names = &mut self.delayed.names.current;
            if names.parent != parent { return Ok(None); }
            let Some(index) = names.resident_vacancy(key) else { return Ok(None) };
            (names, index)
        } else {
            let names = self.delayed.names.for_create(parent)?;
            let index = names.vacant(key)?;
            (names, index)
        };
        if let Some(dir) = directory {
            match dir.lookup(key.text()) {
                Ok(_) => return Err((EEXIST as i32).into()),
                Err(e) if e.code == ENOENT as i32 => {}
                Err(e) => return Err(e),
            }
        }
        if self.delayed.unallocated >= u32::from_le(self.inner.sb.free_inodes_count) {
            if RESIDENT { return Ok(None); }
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
        // An unobserved creator can extend this prefix in place. It owns
        // neither a Vec nor any page frames, including at length zero.
        let data = if pins.creator.is_some() {
            Payload::Zero(0)
        } else {
            Payload::Bytes(Vec::new())
        };
        let (position, record) = if RESIDENT {
            let pos = Slot(resident_slot as u32);
            self.delayed.nodes.len += 1;
            // SAFETY: RESIDENT checked `blocks[resident_slot / SLOTS].records[resident_slot % SLOTS]`
            // is in-bounds and `None` above.
            let rec = unsafe {
                self.delayed.nodes.blocks
                    .get_unchecked_mut(resident_slot / SLOTS)
                    .records
                    .get_unchecked_mut(resident_slot % SLOTS)
            };
            (pos, rec)
        } else {
            self.delayed.nodes.reserve(id)
        };
        // ext4_dir_entry_2 has an eight-byte header and four-byte alignment.
        let dirent_len = (8 + name_len as u16).next_multiple_of(4);
        self.delayed.reserved.dir_bytes += u64::from(dirent_len);
        if RESIDENT {
            // SAFETY: `record` was verified `None` above; skip drop glue.
            unsafe {
                core::ptr::write(
                    record,
                    Some(Pending {
                        parent,
                        name_hash: name.hash(),
                        dirent_len,
                        attr,
                        pins,
                        data,
                        allocated: false,
                    }),
                );
            }
        } else {
            *record = Some(Pending {
                parent,
                name_hash: name.hash(),
                dirent_len,
                attr,
                pins,
                data,
                allocated: false,
            });
        }
        // SAFETY: vacant()/resident_vacancy() return an in-bounds Empty or Deleted bucket.
        let bucket = unsafe { names.buckets.get_unchecked_mut(index) };
        if matches!(bucket, Bucket::Empty) {
            names.used += 1;
        }
        unsafe {
            core::ptr::write(
                bucket,
                Bucket::Live(NamedInode { id, slot: position, name: name.clone() }),
            );
        }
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
            if extra <= self.delayed.byte_limit - self.delayed.bytes {
                return Ok(true);
            }
            let Some(slot) = self.delayed.nodes.oldest(true) else { break };
            let old = self.delayed.nodes.at(slot).attr.ino;
            if old == writer { break; }
            self.publish(old, MaterializeReason::ByteLimit, &mut directory)?;
        }
        Ok(extra <= self.delayed.byte_limit - self.delayed.bytes)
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
        if p.allocated || !p.data.is_empty() || p.attr.size > len as u64
            || self.check_growth(p.attr.size, len as u64).is_err()
        {
            return false;
        }
        if charge > self.delayed.byte_limit - self.delayed.bytes
            && (!reclaim || !matches!(self.reclaim_for(id, charge), Ok(true)))
        {
            return false;
        }
        let p = self.delayed.nodes.at_mut(slot);
        let Some(data) = take(p) else { return false };
        p.data = data;
        self.delayed.reserved.resize(&mut p.attr, len as u64);
        self.delayed.bytes += charge;
        self.delayed.nodes.relink(slot, charge != 0);
        true
    }

    /// Extend an exclusive, fully zero-filled prefix in place. No memory
    /// charge or payload transfer is needed, but disk reservations, initial
    /// write ordering and timestamps must match write_ephemeral.
    #[inline]
    pub fn try_append_ephemeral_zeroes(&mut self, id: u32, offset: usize, len: usize) -> bool {
        let Some(end) = offset.checked_add(len) else { return false };
        if len == 0 || self.check_growth(offset as u64, end as u64).is_err() {
            return false;
        }
        let delayed = &mut self.delayed;
        let Some(slot) = delayed.nodes.position(id) else { return false };
        let p = delayed.nodes.at_mut(slot);
        if p.allocated || p.pins.creator.is_none() || p.pins.file.is_some()
            || p.attr.size != offset as u64
        {
            return false;
        }
        let Payload::Zero(prefix) = &mut p.data else { return false };
        if *prefix != offset {
            return false;
        }
        // All rejection points precede mutation. In particular a miss under
        // the nonblocking caller must leave the whole write available.
        *prefix = end;
        delayed.reserved.resize(&mut p.attr, end as u64);
        if let Some(now) = H::now() {
            p.attr.mtime = now;
            p.attr.ctime = now;
        }
        if offset == 0 {
            delayed.nodes.relink(slot, false);
        }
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
        if p.allocated || p.pins.creator.is_none() || p.pins.file.is_some()
            || p.attr.size != offset as u64 || data.is_empty()
            || self.check_growth(offset as u64, end as u64).is_err()
        {
            return Err(data);
        }
        let p = self.delayed.nodes.at_mut(slot);
        let budget = self.delayed.byte_limit - self.delayed.bytes;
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
        self.delayed.reserved.resize(&mut p.attr, end as u64);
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
        self.check_growth(p.attr.size, end)?;
        // Mutation converts any representation to private bytes. Charge
        // the resulting allocation, including the previous zero prefix.
        let len = p.data.len();
        let charge = p.data.charge();
        let new_charge = len.max(end as usize);
        let required = new_charge.saturating_sub(charge);
        let available = self.delayed.byte_limit - self.delayed.bytes;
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
        if end > p.attr.size {
            self.delayed.reserved.resize(&mut p.attr, end);
        }
        if charge == 0 && new_charge != 0 {
            self.delayed.nodes.relink(slot, true);
        }
        Ok(true)
    }
}
