use core::{marker::PhantomData, mem, time::Duration};

use alloc::{boxed::Box, collections::{BTreeSet, VecDeque}, sync::{Arc, Weak}, vec::Vec};

use crate::{
    DirLookupResult, DirReader, Ext4Error, Ext4Result, FileAttr, InodeRef, InodeType,
    blockdev::{BlockDevice, Ext4BlockDevice},
    error::Context,
    ffi::*,
    util::get_block_size,
};

/// Trigger for successfully publishing a previously delayed inode.
#[derive(Clone, Copy)]
pub enum MaterializeReason {
    FileLimit,
    ByteLimit,
    Other,
}

/// Immutable backing transferred from a cache. Chunks must cover the
/// complete initialized file prefix without holes. Called under the FS lock,
/// so implementations must not acquire the cache lock or perform I/O.
pub trait StagedPages: Send + Sync {
    const GRANULARITY: usize = 1;

    /// Extend an exclusively owned run, or return false without modifying it.
    fn append_run(&mut self, _offset: usize, _other: &mut Self, _len: usize) -> bool {
        false
    }

    fn chunk(&self, offset: usize) -> &[u8];
    fn truncate(&mut self, len: usize);
}

impl StagedPages for core::convert::Infallible {
    fn chunk(&self, _: usize) -> &[u8] { match *self {} }
    fn truncate(&mut self, _: usize) { match *self {} }
}

pub trait SystemHal {
    type Pages: StagedPages = core::convert::Infallible;
    type Retired: Default = ();
    fn inode_materialized(_reason: MaterializeReason) {}
    fn now() -> Option<Duration>;
}

pub struct DummyHal;
impl SystemHal for DummyHal {
    fn now() -> Option<Duration> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct FsConfig {
    pub bcache_size: u32,
}
impl Default for FsConfig {
    fn default() -> Self {
        Self {
            bcache_size: CONFIG_BLOCK_DEV_CACHE_SIZE,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StatFs {
    pub inodes_count: u32,
    pub free_inodes_count: u32,

    pub blocks_count: u64,
    pub free_blocks_count: u64,
    pub block_size: u32,
}

// A successful extension into a newly allocated block cleared the whole block.
#[derive(Clone, Copy)]
struct ZeroTail {
    ino: u32,
    eof: u64,
    end: u64,
}

// Only buffered growth of an empty regular inode enters this cache. A slot
// collision, larger file or explicit flush writes the complete logical image.
const SMALL_BYTES: usize = 16 * 1024;
const SMALL_SLOTS: usize = 256;
const SMALL_WAYS: usize = 4;

// CachedFile submits complete pages, plus an optional short final page.
struct ClosedPage {
    ino: u32,
    offset: u64,
    data: Vec<u8>,
}

struct PendingFile {
    ino: u32,
    // An empty disk inode may have a reserved but unwritten tail. Only the
    // prefix below data.len() has backing bytes. Reads zero the remainder.
    len: u64,
    data: Vec<u8>,
}

#[derive(Default)]
struct InodePins {
    file: Option<Weak<dyn core::any::Any + Send + Sync>>,
    writeback: Weak<()>,
    // The creating open description is pooled. Unlike a Weak, this token
    // does not allocate a control block or keep a recycled slot pinned.
    creator: Option<(&'static core::sync::atomic::AtomicU64, u64)>,
}

impl InodePins {
    fn file_node<T: core::any::Any + Send + Sync>(
        &mut self, create: impl FnOnce() -> Arc<T>,
    ) -> Arc<T> {
        if let Some(node) = self.file.as_ref().and_then(Weak::upgrade) {
            return node.downcast().expect("inconsistent VFS inode type");
        }
        let node = create();
        let weak: Weak<dyn core::any::Any + Send + Sync> = Arc::<T>::downgrade(&node);
        self.file = Some(weak);
        node
    }

    fn writeback_pin(&mut self) -> Arc<()> {
        if let Some(pin) = self.writeback.upgrade() {
            return pin;
        }
        let pin = Arc::new(());
        self.writeback = Arc::downgrade(&pin);
        pin
    }

    fn is_live(&self) -> bool {
        self.creator.is_some_and(|(generation, ticket)| {
            generation.load(core::sync::atomic::Ordering::Acquire) == ticket
        }) || self.writeback.strong_count() != 0
            || self.file.as_ref().is_some_and(|node| node.strong_count() != 0)
    }
}

struct InoMap<V> {
    slots: Vec<Option<(u32, V)>>,
    len: usize,
}

impl<V> Default for InoMap<V> { fn default()->Self { Self::new() } }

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
        // Fibonacci hashing spreads sequential (in particular delayed)
        // inode numbers over the power-of-two table. Use the high bits so
        // nearby keys rarely form clusters that must shift on unlink.
        let shift = (mask as u32).leading_zeros();
        (key.wrapping_mul(0x9E37_79B9) >> shift) as usize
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
        if self.len == 0 { return None; }
        let mask = self.slots.len() - 1;
        let mut idx = Self::hash(key, mask);
        while let Some((k, _)) = &self.slots[idx] {
            if *k == key { return Some(idx); }
            idx = (idx + 1) & mask;
        }
        None
    }

    fn get(&self, key: u32) -> Option<&V> {
        self.slots[self.slot(key)?].as_ref().map(|(_,v)|v)
    }

    fn get_mut(&mut self, key: u32) -> Option<&mut V> {
        let idx=self.slot(key)?;
        self.slots[idx].as_mut().map(|(_,v)|v)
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

    // Only valid until the next insertion or backward-shift deletion.
    fn remove_at(&mut self, idx: usize) -> Option<V> {
        let mask = self.slots.len() - 1;
        let (_, removed) = self.slots[idx].take()?;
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
        Some(removed)
    }

    fn retain(&mut self, mut f: impl FnMut(u32, &mut V) -> bool) {
        if self.len == 0 {
            return;
        }
        let cap = self.slots.len();
        let mask = cap - 1;
        let old = mem::replace(&mut self.slots, (0..cap).map(|_| None).collect());
        self.len = 0;
        for (k, mut v) in old.into_iter().flatten() {
            if f(k, &mut v) {
                let mut idx = Self::hash(k, mask);
                while self.slots[idx].is_some() {
                    idx = (idx + 1) & mask;
                }
                self.slots[idx] = Some((k, v));
                self.len += 1;
            }
        }
    }
}

mod delayed;
use delayed::Delayed;
pub use delayed::Payload as StagedData;

pub struct Ext4Filesystem<Hal: SystemHal, Dev: BlockDevice> {
    inner: Box<ext4_fs>,
    delayed: Delayed<Hal::Pages>,
    retired: Hal::Retired,
    pending: Vec<Option<PendingFile>>,
    closed: VecDeque<ClosedPage>,
    reserved: u64,
    live: InoMap<InodePins>,
    live_gc_threshold: usize,
    orphans: BTreeSet<u32>,
    zero_tails: [Option<ZeroTail>; 16],
    bdev: Ext4BlockDevice<Dev>,
    _phantom: PhantomData<Hal>,
}

impl<Hal: SystemHal, Dev: BlockDevice> Ext4Filesystem<Hal, Dev> {
    pub fn new(dev: Dev, config: FsConfig) -> Ext4Result<Self> {
        Self::new_with_delayed_limits(dev, config, 8192, 64 << 20)
    }

    pub fn new_with_delayed_limits(
        dev: Dev, config: FsConfig, file_limit: usize, byte_limit: usize,
    ) -> Ext4Result<Self> {
        let mut bdev = Ext4BlockDevice::new(dev)?;
        let mut fs = Box::new(unsafe { mem::zeroed() });
        unsafe {
            let bd = bdev.inner.as_mut();
            ext4_fs_init(&mut *fs, bd, false).context("ext4_fs_init")?;

            let bs = get_block_size(&fs.sb);
            ext4_block_set_lb_size(bd, bs);
            ext4_bcache_init_dynamic(bd.bc, config.bcache_size, bs)
                .context("ext4_bcache_init_dynamic")?;
            if bs != (*bd.bc).itemsize {
                return Err(Ext4Error::new(ENOTSUP as _, "block size mismatch"));
            }

            bd.fs = &mut *fs;

            let mut result = Self {
                inner: fs,
                delayed: Delayed::new(file_limit, byte_limit),
                retired: Hal::Retired::default(),
                pending: (0..SMALL_SLOTS).map(|_| None).collect(),
                closed: VecDeque::new(),
                reserved: 0,
                live: InoMap::new(),
                live_gc_threshold: 1024,
                orphans: BTreeSet::new(),
                zero_tails: [None; 16],
                bdev,
                _phantom: PhantomData,
            };
            let bd = result.bdev.inner.as_mut();
            ext4_block_bind_bcache(bd, bd.bc).context("ext4_block_bind_bcache")?;
            ext4_block_cache_write_back(bd, 1).context("enable metadata writeback")?;
            Ok(result)
        }
    }

    fn blocks_for(&self, size: u64) -> u64 {
        let shift = 10 + u32::from_le(self.inner.sb.log_block_size);
        (size >> shift) + u64::from(size & ((1 << shift) - 1) != 0)
    }

    fn pending_slot(&self, ino: u32) -> Option<usize> {
        let base = Self::pending_base(ino);
        (base..base + SMALL_WAYS).find(|&slot| self.pending[slot].as_ref().is_some_and(|p| p.ino == ino))
    }

    fn pending_base(ino: u32) -> usize {
        (ino as usize % (SMALL_SLOTS / SMALL_WAYS)) * SMALL_WAYS
    }

    fn writeback(&mut self, slot: usize) -> Ext4Result<()> {
        let Some(file) = self.pending[slot].take() else { return Ok(()) };
        let len = file.len;
        let result = (|| {
            let mut inode = self.inode_ref(file.ino)?;
            inode.set_len(len)?;
            if inode.write_at(&file.data, 0)? != file.data.len() {
                return Err((EIO as i32).into());
            }
            Ok(())
        })();
        if result.is_err() {
            self.pending[slot] = Some(file);
        } else {
            self.reserved -= self.blocks_for(len);
        }
        result
    }

    fn drain_pending(&mut self) -> Ext4Result<()> {
        if self.reserved != 0 {
            for slot in 0..SMALL_SLOTS {
                self.writeback(slot)?;
            }
        }
        Ok(())
    }

    fn make_space(&mut self, bytes: u64) -> Ext4Result<()> {
        if self.delayed.unallocated != 0 && self.low_space(self.blocks_for(bytes) + 64) {
            self.drain_delayed()?;
        }
        self.make_pending_space(bytes)
    }

    // Publication consumes its own reservation. Do not re-enter drain_delayed.
    fn make_pending_space(&mut self, bytes: u64) -> Ext4Result<()> {
        if self.reserved != 0 && self.free_blocks() <= self.blocks_for(bytes) + 64 {
            self.drain_pending()?;
        }
        Ok(())
    }

    fn publish_pins(&mut self, ino: u32, pins: InodePins) {
        if self.live.len() >= self.live_gc_threshold {
            self.live.retain(|_, p| p.is_live());
            self.live_gc_threshold = (self.live.len() * 2).max(1024);
        }
        self.live.insert(ino, pins);
    }

    /// Track the VFS inode allocation itself across hard links and open handles.
    pub fn file_node<T: core::any::Any + Send + Sync>(
        &mut self, ino: u32, create: impl FnOnce() -> Arc<T>,
    ) -> Arc<T> {
        if let Some(staged) = self.delayed.nodes.get_mut(ino) {
            return staged.pins.file_node(create);
        }
        if let Some(pins) = self.live.get_mut(ino) {
            return pins.file_node(create);
        }
        let mut pins = InodePins::default();
        let node = pins.file_node(create);
        self.publish_pins(ino, pins);
        node
    }

    /// Hold an inode through writeback independently of its VFS handles.
    pub fn pin(&mut self, ino: u32) -> Arc<()> {
        if let Some(staged) = self.delayed.nodes.get_mut(ino) {
            return staged.pins.writeback_pin();
        }
        if let Some(pins) = self.live.get_mut(ino) {
            return pins.writeback_pin();
        }
        let mut pins = InodePins::default();
        let pin = pins.writeback_pin();
        self.publish_pins(ino, pins);
        pin
    }

    /// An open handle pins this inode after its last directory link disappears.
    pub fn is_orphan(&self, ino: u32) -> bool {
        self.orphans.contains(&ino)
    }

    /// Record close timestamps directly in an unmaterialized inode.
    /// Return false when applying the update would require backing-store I/O.
    pub fn stage_close_times(&mut self, ino: u32, atime: Option<Duration>, mtime: Duration) -> bool {
        let Some(p) = self.delayed.nodes.get_mut(ino) else { return false };
        if let Some(time) = atime {
            p.attr.atime = time;
        }
        p.attr.mtime = mtime;
        p.attr.ctime = mtime;
        true
    }

    /// Persist close-time timestamps without moving ctime to the later flush.
    pub fn write_close_times(&mut self, ino: u32, atime: Option<Duration>, mtime: Duration) -> Ext4Result<()> {
        if self.stage_close_times(ino, atime, mtime) {
            return Ok(());
        }
        let ino=self.disk_ino(ino);

        let mut inode = self.load_inode(ino)?;
        if let Some(time) = atime { inode.set_atime(&time); }
        inode.set_mtime(&mtime);
        inode.set_ctime(&mtime);
        Ok(())
    }

    fn release_inode(&mut self, inode: &mut InodeRef<Hal>) -> Ext4Result<()> {
        let ino = inode.ino();
        if inode.size() != 0 || inode.blocks_count() != 0 {
            inode.truncate(0)?;
        }
        unsafe {
            ext4_inode_set_del_time(inode.inner.inode, u32::MAX);
            inode.mark_dirty();
            ext4_fs_free_inode(&mut inode.inner).context("free unlinked inode")?;
        }
        if let Some(slot) = self.pending_slot(ino) {
            let len = self.pending[slot].take().unwrap().len;
            self.reserved -= self.blocks_for(len);
        }
        if !self.closed.is_empty() {
            self.closed.retain(|p| p.ino != ino);
        }
        let visible=self.delayed.visible.remove(ino).unwrap_or(ino);
        self.delayed.disk.remove(visible);
        self.live.remove(visible);
        Ok(())
    }

    fn reap_orphans(&mut self) -> Ext4Result<()> {
        if self.orphans.is_empty() {
            return Ok(());
        }
        while let Some(ino) = self.orphans.iter().copied().find(|&i|
            self.live.get(i).is_none_or(|pins| !pins.is_live())) {
            let mut inode = self.inode_ref(self.disk_ino(ino))?;
            self.release_inode(&mut inode)?;
            self.orphans.remove(&ino);
        }
        Ok(())
    }

    pub fn length(&mut self, ino: u32) -> Ext4Result<u64> {
        self.delayed.touch(ino);
        if let Some(p)=self.delayed.nodes.get(ino) {return Ok(p.attr.size);}
        let ino=self.disk_ino(ino);

        if let Some(slot) = self.pending_slot(ino) {
            return Ok(self.pending[slot].as_ref().unwrap().len);
        }
        Ok(self.load_inode(ino)?.size())
    }

    pub fn update_attrs(&mut self, ino: u32, mode: Option<u32>, owner: Option<(u32, u32)>,
                        atime: Option<Duration>, mtime: Option<Duration>) -> Ext4Result<()> {
        if let Some(p)=self.delayed.nodes.get_mut(ino) {
            if let Some(mode)=mode {p.attr.mode=(p.attr.mode & !0xfff)|(mode & 0xfff);}
            if let Some((u,g))=owner {p.attr.uid=u;p.attr.gid=g;}
            if let Some(t)=atime {p.attr.atime=t;} if let Some(t)=mtime {p.attr.mtime=t;}
            p.attr.ctime=Hal::now().unwrap_or_default(); return Ok(());
        }
        let ino=self.disk_ino(ino);

        let mut inode = self.load_inode(ino)?;
        if let Some(mode) = mode { inode.set_mode((inode.mode() & !0xfff) | mode); }
        if let Some((uid, gid)) = owner { inode.set_owner(uid as _, gid as _); }
        if let Some(t) = atime { inode.set_atime(&t); }
        if let Some(t) = mtime { inode.set_mtime(&t); }
        inode.update_ctime();
        Ok(())
    }

    fn inode_ref(&mut self, ino: u32) -> Ext4Result<InodeRef<Hal>> {
        // A mutable inode handle may overwrite, truncate or release this inode.
        let slot = ino as usize % self.zero_tails.len();
        self.zero_tails[slot] = None;
        self.load_inode(ino)
    }

    fn load_inode(&mut self, ino: u32) -> Ext4Result<InodeRef<Hal>> {
        unsafe {
            // Only a successful C call transfers a reference to be put on Drop.
            let mut raw = mem::zeroed();
            ext4_fs_get_inode_ref(self.inner.as_mut(), ino, &mut raw)
                .context("ext4_fs_get_inode_ref")?;
            Ok(InodeRef::new(raw))
        }
    }
    fn clone_ref(&mut self, inode: &InodeRef<Hal>) -> InodeRef<Hal> {
        self.inode_ref(inode.ino()).expect("inode ref clone failed")
    }

    pub fn with_inode_ref<R>(
        &mut self,
        ino: u32,
        f: impl FnOnce(&mut InodeRef<Hal>) -> Ext4Result<R>,
    ) -> Ext4Result<R> {
        self.materialize(ino)?;
        let ino=self.disk_ino(ino);
        self.flush_inode_data(ino)?;
        let mut inode = self.inode_ref(ino)?;
        f(&mut inode)
    }

    fn flush_inode_data(&mut self, ino: u32) -> Ext4Result<()> {
        if let Some(slot) = self.pending_slot(ino) {
            self.writeback(slot)?;
        }
        self.flush_closed_inode(ino)
    }

    pub fn sync_inode_data(&mut self, ino: u32) -> Ext4Result<()> {
        self.materialize(ino)?;
        self.flush_inode_data(self.disk_ino(ino))
    }

    pub(crate) fn alloc_inode(&mut self, ty: InodeType) -> Ext4Result<InodeRef<Hal>> {
        unsafe {
            let ty = match ty {
                InodeType::Fifo => EXT4_DE_FIFO,
                InodeType::CharacterDevice => EXT4_DE_CHRDEV,
                InodeType::Directory => EXT4_DE_DIR,
                InodeType::BlockDevice => EXT4_DE_BLKDEV,
                InodeType::RegularFile => EXT4_DE_REG_FILE,
                InodeType::Symlink => EXT4_DE_SYMLINK,
                InodeType::Socket => EXT4_DE_SOCK,
                InodeType::Unknown => EXT4_DE_UNKNOWN,
            };
            // ENOSPC and I/O errors leave no owned inode reference.
            let mut raw = mem::zeroed();
            ext4_fs_alloc_inode(self.inner.as_mut(), &mut raw, ty as _)
                .context("ext4_fs_alloc_inode")?;
            let mut result = InodeRef::new(raw);
            let slot = result.ino() as usize % self.zero_tails.len();
            self.zero_tails[slot] = None;
            ext4_fs_inode_blocks_init(self.inner.as_mut(), &mut result.inner);
            Ok(result)
        }
    }

    pub fn get_attr(&mut self, ino: u32, attr: &mut FileAttr) -> Ext4Result<()> {
        self.delayed.touch(ino);
        if let Some(p)=self.delayed.nodes.get(ino) { *attr=p.attr.clone(); return Ok(()); }
        let ino=self.disk_ino(ino);

        self.load_inode(ino)?.get_attr(attr);
        attr.ino=self.visible_ino(ino);
        if let Some(slot) = self.pending_slot(ino) {
            attr.size = self.pending[slot].as_ref().unwrap().len;
            attr.blocks = self.blocks_for(attr.size) * (attr.block_size / 512);
        }
        Ok(())
    }

    pub fn read_at(&mut self, ino: u32, buf: &mut [u8], offset: u64) -> Ext4Result<usize> {
        self.delayed.touch(ino);
        if let Some(p)=self.delayed.nodes.get(ino) {
            let n=p.attr.size.saturating_sub(offset).min(buf.len() as u64) as usize;
            let copied=p.data.len().saturating_sub(offset as usize).min(n);
            if copied != 0 {
                p.data.read(offset as usize, &mut buf[..copied]);
            }
            buf[copied..n].fill(0);return Ok(n);
        }
        let ino=self.disk_ino(ino);

        if let Some(slot) = self.pending_slot(ino) {
            let file = self.pending[slot].as_ref().unwrap();
            let n = file.len.saturating_sub(offset).min(buf.len() as u64) as usize;
            let start = offset.min(file.data.len() as u64) as usize;
            let copied = n.min(file.data.len() - start);
            buf[..copied].copy_from_slice(&file.data[start..start + copied]);
            buf[copied..n].fill(0);
            return Ok(n);
        }
        if self.closed.is_empty() { return self.load_inode(ino)?.read_at(buf, offset); }
        if let Some(i) = self.closed.iter().position(|p| p.ino == ino && offset >= p.offset
            && offset - p.offset < p.data.len() as u64
            && buf.len() <= p.data.len() - (offset - p.offset) as usize)
        {
            let p = self.closed.remove(i).unwrap();
            let start = (offset - p.offset) as usize;
            buf.copy_from_slice(&p.data[start..start + buf.len()]);
            self.closed.push_back(p);
            return Ok(buf.len());
        }
        let n = self.load_inode(ino)?.read_at(buf, offset)?;
        for p in self.closed.iter().filter(|p| p.ino == ino) {
            let first = offset.max(p.offset);
            let end = (offset + n as u64).min(p.offset + p.data.len() as u64);
            if first < end {
                let src = (first - p.offset) as usize;
                buf[(first-offset) as usize..(end-offset) as usize]
                    .copy_from_slice(&p.data[src..src+(end-first) as usize]);
            }
        }
        Ok(n)
    }
    fn flush_closed_at(&mut self, index: usize) -> Ext4Result<()> {
        let p = self.closed.remove(index).unwrap();
        let result = self.inode_ref(p.ino).and_then(|mut inode| inode.write_at(&p.data, p.offset))
            .and_then(|n| if n == p.data.len() { Ok(()) } else {
                Err(Ext4Error::new(EIO as _, "short closed-page write"))
            });
        if result.is_err() { self.closed.insert(index, p); }
        result
    }

    fn flush_closed_inode(&mut self, ino: u32) -> Ext4Result<()> {
        while let Some(i) = self.closed.iter().position(|p| p.ino == ino) {
            self.flush_closed_at(i)?;
        }
        Ok(())
    }

    /// Hand off buffered data at last close. Space and length were established
    /// by ensure_len before the write became visible to the application.
    pub fn write_on_close(&mut self, ino: u32, data: &[u8], offset: u64) -> Ext4Result<usize> {
        if data.is_empty() || self.stage_write(ino,data,offset)? {return Ok(data.len());}
        let ino=self.disk_ino(ino);

        if self.pending_slot(ino).is_some() || offset % 4096 != 0 {
            return self.write_at(ino, data, offset);
        }
        for (index, bytes) in data.chunks(4096).enumerate() {
            let pos = offset + (index * 4096) as u64;
            if let Some(i) = self.closed.iter().position(|p| p.ino == ino && p.offset == pos) {
                let mut p = self.closed.remove(i).unwrap();
                p.data.clear();
                p.data.extend_from_slice(bytes);
                self.closed.push_back(p);
            } else {
                if self.closed.len() == 256 { self.flush_closed_at(0)?; }
                self.closed.push_back(ClosedPage { ino, offset: pos, data: bytes.to_vec() });
            }
        }
        Ok(data.len())
    }

    pub fn write_at(&mut self, ino: u32, buf: &[u8], offset: u64) -> Ext4Result<usize> {
        if buf.is_empty() || self.stage_write(ino,buf,offset)? { return Ok(buf.len()); }
        let ino=self.disk_ino(ino);

        let end = offset.checked_add(buf.len() as u64)
            .ok_or(Ext4Error::new(EFBIG as _, "write offset overflow"))?;
        if let Some(slot) = self.pending_slot(ino) {
            let file = self.pending[slot].as_mut().unwrap();
            if end <= file.data.len() as u64 {
                file.data[offset as usize..end as usize].copy_from_slice(buf);
                return Ok(buf.len());
            }
            self.writeback(slot)?;
        }
        self.flush_closed_inode(ino)?;
        self.make_space(end)?;
        self.inode_ref(ino)?.write_at(buf, offset)
    }

    // Continue buffered growth of an initially empty inode. Reserve space
    // before publishing the new EOF. No allocation, I/O or eviction here.
    // The first write into the unbacked suffix goes through writeback()
    // and materializes the complete length before submitting data.
    #[inline]
    fn extend_pending(
        &mut self, ino: u32, expected: Option<u64>, end: u64, fill: impl FnOnce() -> bool,
    ) -> bool {
        if end > self.delayed.byte_limit as u64 { return false; }
        let Some(slot) = self.pending_slot(ino) else { return false };
        let old = self.pending[slot].as_ref().unwrap().len;
        if expected.is_some_and(|n| n != old) { return false; }
        if end <= old { return expected.is_none(); }
        // Keep the deferred run within the direct page cache. Sparse
        // jumps and larger files use ordinary ext4 block allocation.
        if end - old > 4096 || end > 512 * 4096 { return false; }
        let needed = self.blocks_for(end) - self.blocks_for(old);
        if self.low_space(needed + 64) || !fill() { return false; }
        self.pending[slot].as_mut().unwrap().len = end;
        self.reserved += needed;
        true
    }

    pub fn ensure_len(&mut self, ino: u32, end: u64, on_growth: impl FnOnce()) -> Ext4Result<()> {
        if end > self.delayed.byte_limit as u64 { self.materialize_for(ino, MaterializeReason::ByteLimit)?; }
        if let Some(old) = self.resize_staged(ino, end, true)? {
            if end > old {
                on_growth();
            }
            return Ok(());
        }
        let ino=self.disk_ino(ino);

        let mut on_growth = Some(on_growth);
        if end > SMALL_BYTES as u64 && self.extend_pending(ino, None, end, || {
            on_growth.take().unwrap()();
            true
        }) {
            return Ok(());
        }
        if end != 0 && end <= SMALL_BYTES as u64 {
            let existing = self.pending_slot(ino);
            let old = existing.map(|i| self.pending[i].as_ref().unwrap().len as usize);
            if old.is_some_and(|n| end <= n as u64) { return Ok(()); }
            if old.is_some() || {
                let inode = self.load_inode(ino)?;
                inode.size() == 0 && inode.inode_type() == InodeType::RegularFile
            } {
                let needed = self.blocks_for(end) - self.blocks_for(old.unwrap_or(0) as u64);
                if !self.low_space(needed + 64) {
                    let slot = existing.unwrap_or_else(|| {
                        let base = Self::pending_base(ino);
                        (base..base + SMALL_WAYS).find(|&i| self.pending[i].is_none())
                            .unwrap_or(base + (ino as usize / (SMALL_SLOTS / SMALL_WAYS)) % SMALL_WAYS)
                    });
                    if old.is_none() {
                        self.writeback(slot)?;
                    }
                    let mut file = self.pending[slot].take().unwrap_or_else(|| PendingFile {
                        ino, len: 0, data: Vec::new(),
                    });
                    if file.data.try_reserve(end as usize - file.data.len()).is_ok() {
                        on_growth.take().unwrap()();
                        file.data.resize(end as usize, 0);
                        file.len = end;
                        self.pending[slot] = Some(file);
                        self.reserved += needed;
                        return Ok(());
                    }
                    if old.is_some() { self.pending[slot] = Some(file); }
                }
            }
        }
        if let Some(slot) = self.pending_slot(ino) { self.writeback(slot)?; }
        self.make_space(end)?;
        let slot = ino as usize % self.zero_tails.len();
        let tail = self.zero_tails[slot].filter(|t| t.ino == ino);
        let mut inode = self.load_inode(ino)?;
        let old = inode.size();
        if end <= old {
            return Ok(());
        }

        on_growth.unwrap()();
        self.zero_tails[slot] = None;
        if let Some(t) = tail.filter(|t| t.eof == old && end <= t.end) {
            // Only previously initialized bytes become visible.
            unsafe { ext4_inode_set_size(inode.inner.inode, end) };
            inode.mark_dirty();
            self.zero_tails[slot] = Some(ZeroTail { eof: end, ..t });
        } else {
            inode.set_len(end)?;
            let block = u64::from(get_block_size(inode.superblock()));
            if end.div_ceil(block) > old.div_ceil(block) && end % block != 0 {
                self.zero_tails[slot] = Some(ZeroTail { ino, eof: end, end: end.next_multiple_of(block) });
            }
        }
        Ok(())
    }

    pub fn set_len(&mut self, ino: u32, len: u64) -> Ext4Result<()> {
        if len > self.delayed.byte_limit as u64 { self.materialize_for(ino, MaterializeReason::ByteLimit)?; }
        if self.resize_staged(ino, len, false)?.is_some() {
            return Ok(());
        }
        let ino=self.disk_ino(ino);

        self.flush_closed_inode(ino)?;
        if let Some(slot) = self.pending_slot(ino) { self.writeback(slot)?; }
        self.make_space(len)?;
        self.inode_ref(ino)?.set_len(len)
    }
    pub fn set_symlink(&mut self, ino: u32, buf: &[u8]) -> Ext4Result<()> {
        self.inode_ref(ino)?.set_symlink(buf)
    }
    pub fn lookup(&mut self, parent: u32, name: &str) -> Ext4Result<DirLookupResult<Hal>> {
        self.inode_ref(parent)?.lookup(name)
    }
    pub fn read_dir(&mut self, parent: u32, offset: u64) -> Ext4Result<DirReader<Hal>> {
        self.inode_ref(parent)?.read_dir(offset)
    }

    pub fn create(&mut self, parent: u32, name: &str, ty: InodeType, mode: u32) -> Ext4Result<u32> {
        self.create_with_owner(parent, name, ty, mode, None)
    }

    pub fn create_with_owner(
        &mut self, parent: u32, name: &str, ty: InodeType, mode: u32, owner: Option<(u32, u32)>,
    ) -> Ext4Result<u32> {
        self.create_inode(parent, name, ty, mode, owner).map(|child| child.ino())
    }

    /// Snapshot attributes while the freshly allocated inode is still pinned.
    pub fn create_with_attrs(
        &mut self, parent: u32, name: &str, ty: InodeType, mode: u32, owner: Option<(u32, u32)>,
    ) -> Ext4Result<FileAttr> {
        let child = self.create_inode(parent, name, ty, mode, owner)?;
        let mut attr = FileAttr::default();
        child.get_attr(&mut attr);
        Ok(attr)
    }

    fn create_inode(
        &mut self, parent: u32, name: &str, ty: InodeType, mode: u32, owner: Option<(u32, u32)>,
    ) -> Ext4Result<InodeRef<Hal>> {
        if self.pending_name(parent, name).is_some() {
            return Err((EEXIST as i32).into());
        }
        self.reap_orphans()?;
        self.make_space(0)?;
        // Direct creations must leave room for all previously accepted
        // delayed inodes. Publishing one of those uses its own reservation.
        if self.delayed.unallocated >= u32::from_le(self.inner.sb.free_inodes_count) {
            return Err((ENOSPC as i32).into());
        }
        let mut parent = self.inode_ref(parent)?;
        let mut child = self.alloc_inode(ty)?;
        // Initialize a directory before exposing its name. Even if the
        // parent has room, the new directory needs a block of its own.
        if ty == InodeType::Directory {
            let init = self.inode_ref(child.ino())
                .and_then(|mut dot| child.add_entry(".", &mut dot))
                .and_then(|_| child.add_entry("..", &mut parent));
            if let Err(err) = init {
                child.set_nlink(0);
                self.release_inode(&mut child)?;
                return Err(err);
            }
        }
        if let Err(err) = parent.add_entry(name, &mut child) {
            // A block write can fail after the entry was installed. Never
            // recycle its inode while a directory still points at it.
            match self.lookup(parent.ino(), name) {
                Ok(mut found) => {
                    if found.entry().ino() == child.ino() {
                        child.inc_nlink();
                        found.remove(&mut child)?;
                    }
                }
                Err(e) if e.code == ENOENT as i32 => {}
                Err(e) => return Err(e),
            }
            if ty == InodeType::Directory {
                parent.dec_nlink();
                child.set_nlink(0);
            }
            self.release_inode(&mut child)?;
            return Err(err);
        }
        child.set_mode((child.mode() & !0o777) | (mode & 0o777));

        if let Some((uid, gid)) = owner {
            child.set_owner(uid as _, gid as _);
        }
        child.update_ctime();
        Ok(child)
    }

    pub fn rename(
        &mut self,
        src_dir: u32,
        src_name: &str,
        dst_dir: u32,
        dst_name: &str,
    ) -> Ext4Result {
        self.materialize_name(src_dir,src_name)?;
        self.materialize_name(dst_dir,dst_name)?;

        self.make_space(0)?;
        let mut src_dir_ref = self.inode_ref(src_dir)?;
        let mut dst_dir_ref = self.inode_ref(dst_dir)?;

        // TODO: optimize
        match self.unlink(dst_dir, dst_name) {
            Ok(_) => {}
            Err(err) if err.code == ENOENT as i32 => {}
            Err(err) => return Err(err),
        }

        let src = self.lookup(src_dir, src_name)?.entry().ino();

        let mut src_ref = self.inode_ref(src)?;
        if src_ref.is_dir() {
            let mut result = self.clone_ref(&src_ref).lookup("..")?;
            result.entry().raw_entry_mut().set_ino(dst_dir);
            src_dir_ref.dec_nlink();
            dst_dir_ref.inc_nlink();
        }
        src_dir_ref.remove_entry(src_name, &mut src_ref)?;
        self.forget_cookie(src_dir, self.visible_ino(src), fs_name::NameKey::new(src_name));
        dst_dir_ref.add_entry(dst_name, &mut src_ref)?;

        Ok(())
    }

    pub fn link(&mut self, dir: u32, name: &str, child: u32) -> Ext4Result {
        self.materialize(child)?;
        self.materialize_name(dir,name)?;
        let child=self.disk_ino(child);

        self.make_space(0)?;
        let mut child_ref = self.inode_ref(child)?;
        if child_ref.is_dir() {
            return Err(Ext4Error::new(EISDIR as _, "cannot link to directory"));
        }
        self.inode_ref(dir)?.add_entry(name, &mut child_ref)?;
        Ok(())
    }

    pub fn unlink(&mut self, dir: u32, name: &str) -> Ext4Result {
        self.unlink_with(dir, name, |_| {})
    }

    /// Notify the caller of the target before the first namespace mutation.
    pub fn unlink_with(
        &mut self, dir: u32, name: &str, invalidate: impl FnOnce(u32),
    ) -> Ext4Result {
        self.unlink_with_status(dir, name, invalidate).map(|_| ())
    }

    /// Return the removed inode and whether another directory link survives.
    pub fn unlink_with_status(
        &mut self, dir: u32, name: &str, invalidate: impl FnOnce(u32),
    ) -> Ext4Result<(u32, bool)> {
        self.unlink_key_with_status(dir, fs_name::NameKey::new(name), invalidate)
    }

    pub fn unlink_key_with_status(
        &mut self, dir: u32, key: fs_name::NameKey<'_>, invalidate: impl FnOnce(u32),
    ) -> Ext4Result<(u32, bool)> {
        use delayed::StagedUnlink;
        let name = key.text();
        let mut invalidate = Some(invalidate);
        match self.unlink_staged(dir, key, &mut invalidate) {
            Some(StagedUnlink::Removed(id)) => return Ok((id, false)),
            Some(StagedUnlink::Pinned(id)) => self.materialize(id)?,
            Some(StagedUnlink::Allocated(id)) => {
                // A failed materialization may already have published a link.
                let disk = *self.delayed.disk.get(id).ok_or_else(|| Ext4Error::new(EIO as _, None))?;
                let mut inode = self.inode_ref(disk)?;
                match self.lookup(dir, name) {
                    Ok(mut found) => {
                        if found.entry().ino() != disk { return Err((EEXIST as i32).into()); }
                        if inode.nlink() == 0 { inode.inc_nlink(); }
                        found.remove(&mut inode)?;
                    }
                    Err(err) if err.code == ENOENT as i32 => {}
                    Err(err) => return Err(err),
                }
                self.release_inode(&mut inode)?;
                invalidate.take().unwrap()(id);
                self.forget_cookie(dir, id, key);
                let _ = self.delayed.remove(id);
                return Ok((id, false));
            }
            None => {}
        }
        let invalidate = invalidate.unwrap();
        self.reap_orphans()?;
        let dir_ref = self.inode_ref(dir)?;
        if !dir_ref.is_dir() {
            return Err(Ext4Error::new(ENOTDIR as _, None));
        }
        let mut found = dir_ref.lookup(name)?;
        let child = found.entry().ino();
        let visible=self.visible_ino(child);
        invalidate(visible);
        let mut child_ref = self.inode_ref(child)?;
        if child_ref.is_dir() {
            if self.has_pending_children(child) || self.clone_ref(&child_ref).has_children()? {
                return Err(Ext4Error::new(ENOTEMPTY as _, None));
            }
            // According to `ext4_trunc_dir`
            let bs = get_block_size(&self.inner.as_mut().sb);
            child_ref.truncate(bs as _)?;
            // The mount lock protects the parent entry while checking and
            // truncating the child. Consume the same pinned leaf exactly once.
            found.remove_dir(&mut child_ref)?;
        } else {
            // No directory mutation occurred since lookup. Reuse its pinned block.
            found.remove(&mut child_ref)?;
        }
        self.forget_cookie(dir, visible, key);
        let still_linked = child_ref.nlink() != 0;
        if !still_linked {
            if self.live.get(visible).is_some_and(InodePins::is_live) {
                self.orphans.insert(visible);
            } else {
                self.release_inode(&mut child_ref)?;
            }
        }
        Ok((visible, still_linked))
    }

    pub fn stat(&mut self) -> Ext4Result<StatFs> {
        let sb = &self.inner.sb;
        Ok(StatFs {
            inodes_count: u32::from_le(sb.inodes_count),
            free_inodes_count: u32::from_le(sb.free_inodes_count).saturating_sub(self.delayed.unallocated),
            blocks_count: (u32::from_le(sb.blocks_count_hi) as u64) << 32
                | u32::from_le(sb.blocks_count_lo) as u64,
            free_blocks_count: self.free_blocks(),
            block_size: get_block_size(sb),
        })
    }

    pub fn flush(&mut self) -> Ext4Result<()> {
        self.retired = Hal::Retired::default();
        self.drain_delayed()?;

        self.reap_orphans()?;
        while !self.closed.is_empty() { self.flush_closed_at(0)?; }
        self.drain_pending()?;
        self.flush_device_cache()
    }

    /// Persist submitted blocks, allocation counters and the device cache.
    /// Callers must first submit the file data and metadata they need.
    pub fn flush_device_cache(&mut self) -> Ext4Result<()> {
        unsafe {
            ext4_block_cache_flush(self.bdev.inner.as_mut()).context("ext4_cache_flush")?;
            // Block group descriptors have already reached the device. Persist
            // the matching allocation counters from the in-memory superblock.
            let fs = self.inner.as_mut();
            if !fs.read_only {
                ext4_sb_write(fs.bdev, &mut fs.sb).context("ext4_sb_write")?;
            }
        }
        self.bdev.flush_device()
    }
}

impl<Hal: SystemHal, Dev: BlockDevice> Drop for Ext4Filesystem<Hal, Dev> {
    fn drop(&mut self) {
        if let Err(err) = self.flush() {
            log::error!("ext4 final writeback failed: {err:?}");
        }
        unsafe {
            let r = ext4_fs_fini(self.inner.as_mut());
            if r != 0 {
                log::error!("ext4_fs_fini failed: {}", Ext4Error::new(r, None));
            }
            let bdev = self.bdev.inner.as_mut();
            ext4_bcache_cleanup(bdev.bc);
            ext4_block_fini(bdev);
            ext4_bcache_fini_dynamic(bdev.bc);
        }
    }
}
