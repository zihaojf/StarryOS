use alloc::{
    boxed::Box,
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
#[cfg(any(feature = "times", feature = "ext4"))]
use core::sync::atomic::AtomicU8;
use core::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
    task::Context,
};

use axalloc::{UsageKind, global_allocator};
use axfs_ng_vfs::{
    FileNode, Location, NodeFlags, NodePermission, NodeType, VfsError, VfsResult, path::Path,
};
use axhal::mem::{PhysAddr, VirtAddr, virt_to_phys};
use axio::{SeekFrom, prelude::*};
use axpoll::{IoEvents, Pollable};
use axsync::Mutex;
use intrusive_collections::{LinkedList, LinkedListAtomicLink, intrusive_adapter};

use super::FsContext;

bitflags::bitflags! {
    /// Flags describing the access mode of an opened file.
    #[derive(Debug, Clone, Copy)]
    pub struct FileFlags: u8 {
        /// Read access.
        const READ = 1;
        /// Write access.
        const WRITE = 2;
        /// Execute access.
        const EXECUTE = 4;
        /// Append mode — writes always go to the end of the file.
        const APPEND = 8;
        /// Path-only handle, no actual I/O is permitted.
        const PATH = 16;
        /// Commands do not consume the read position, and seeks leave it unchanged.
        const CONTROL = 32;
    }
}

/// Results returned by [`OpenOptions::open`].
pub enum OpenResult {
    /// The opened path is a regular file.
    File(File),
    /// The opened path is a directory.
    Dir(Location),
}

impl OpenResult {
    /// Converts into a [`File`], returning an error if this is a directory.
    pub fn into_file(self) -> VfsResult<File> {
        match self {
            Self::File(file) => Ok(file),
            Self::Dir(_) => Err(VfsError::IsADirectory),
        }
    }

    /// Converts into a [`Location`], returning an error if this is a file.
    pub fn into_dir(self) -> VfsResult<Location> {
        match self {
            Self::Dir(dir) => Ok(dir),
            Self::File(_) => Err(VfsError::NotADirectory),
        }
    }

    /// Extracts the underlying [`Location`] regardless of variant.
    pub fn into_location(self) -> Location {
        match self {
            Self::File(file) => file.location().clone(),
            Self::Dir(dir) => dir,
        }
    }
}

/// Options and flags which can be used to configure how a file is opened.
#[derive(Debug, Clone)]
pub struct OpenOptions {
    // generic
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
    directory: bool,
    no_follow: bool,
    direct: bool,
    user: Option<(u32, u32)>,
    path: bool,
    node_type: NodeType,
    // system-specific
    mode: u32,
}

impl OpenOptions {
    /// Creates a blank new set of options ready for configuration.
    pub fn new() -> Self {
        Self {
            // generic
            read: false,
            write: false,
            append: false,
            truncate: false,
            create: false,
            create_new: false,
            directory: false,
            no_follow: false,
            direct: false,
            user: None,
            path: false,
            node_type: NodeType::RegularFile,
            // system-specific
            mode: 0o666,
        }
    }

    /// Sets the option for read access.
    pub fn read(&mut self, read: bool) -> &mut Self {
        self.read = read;
        self
    }

    /// Sets the option for write access.
    pub fn write(&mut self, write: bool) -> &mut Self {
        self.write = write;
        self
    }

    /// Sets the option for the append mode.
    pub fn append(&mut self, append: bool) -> &mut Self {
        self.append = append;
        self
    }

    /// Sets the option for truncating a previous file.
    pub fn truncate(&mut self, truncate: bool) -> &mut Self {
        self.truncate = truncate;
        self
    }

    /// Sets the option to create a new file, or open it if it already exists.
    pub fn create(&mut self, create: bool) -> &mut Self {
        self.create = create;
        self
    }

    /// Sets the option to create a new file, failing if it already exists.
    pub fn create_new(&mut self, create_new: bool) -> &mut Self {
        self.create_new = create_new;
        self
    }

    /// Sets the option to open directory instead.
    pub fn directory(&mut self, directory: bool) -> &mut Self {
        self.directory = directory;
        self
    }

    /// Sets the option to not follow symlinks.
    pub fn no_follow(&mut self, no_follow: bool) -> &mut Self {
        self.no_follow = no_follow;
        self
    }

    /// Sets the option to open the file with direct I/O.\
    pub fn direct(&mut self, direct: bool) -> &mut Self {
        self.direct = direct;
        self
    }

    /// Sets the user and group id to open the file with.
    pub fn user(&mut self, uid: u32, gid: u32) -> &mut Self {
        self.user = Some((uid, gid));
        self
    }

    /// Sets the option for path only access.
    pub fn path(&mut self, path: bool) -> &mut Self {
        self.path = path;
        self
    }

    /// Sets the node type for the file.
    ///
    /// This will only be used if the file is created.
    pub fn node_type(&mut self, node_type: NodeType) -> &mut Self {
        self.node_type = node_type;
        self
    }

    /// Sets the mode bits that a new file will be created with.
    pub fn mode(&mut self, mode: u32) -> &mut Self {
        self.mode = mode;
        self
    }

    fn _open(&self, loc: Location) -> VfsResult<OpenResult> {
        self._open_inner(loc, false)
    }

    fn _open_inner(&self, loc: Location, fresh: bool) -> VfsResult<OpenResult> {
        let flags = self.to_flags()?;

        if self.directory {
            if flags.contains(FileFlags::WRITE) {
                return Err(VfsError::IsADirectory);
            }
            loc.check_is_dir()?;
        }
        if loc.is_dir() {
            return Ok(OpenResult::Dir(loc));
        }

        // TODO(mivik): is this correct?
        let non_cacheable_type = matches!(
            loc.node_type(),
            NodeType::CharacterDevice | NodeType::Fifo | NodeType::Socket
        );

        let direct = non_cacheable_type
            || self.path
            || self.direct
            || loc.flags().contains(NodeFlags::NON_CACHEABLE);
        let use_cache = !direct || loc.flags().intersects(NodeFlags::ALWAYS_CACHE | NodeFlags::DIRECT_MEMORY);

        #[cfg(feature = "ext4")]
        if !use_cache && let Ok(inode) = loc.entry().downcast::<crate::fs::ext4::Inode>() {
            inode.flush_and_evict_retained()?;
        }

        if use_cache && fresh && !self.truncate {
            return Ok(OpenResult::File(File::from_backend(
                OpenBackend::Lazy(loc, spin::Once::new()), flags,
            )));
        }
        let backend = if use_cache {
            FileBackend::new_cached(loc)
        } else {
            FileBackend::new_direct(loc)
        };
        if self.truncate {
            // Resize via the same backend that the caller will keep. In
            // particular, invalidate shared pages before exposing the fd.
            backend.set_len(0)?;
        }
        Ok(OpenResult::File(File::new(backend, flags)))
    }

    /// Opens a file at the given [`Location`] using these options.
    pub fn open_loc(&self, loc: Location) -> VfsResult<OpenResult> {
        if !self.is_valid() {
            return Err(VfsError::InvalidInput);
        }
        self._open_inner(loc, false)
    }

    /// Open an existing regular file after the syscall layer has authorized
    /// O_TRUNC independently of the requested access mode (including append).
    pub fn open_loc_truncated(&self, loc: Location) -> VfsResult<OpenResult> {
        if !self.is_valid() || self.path || loc.node_type() != NodeType::RegularFile {
            return Err(VfsError::InvalidInput);
        }
        let mut options = self.clone();
        options.truncate = true;
        options._open_inner(loc, false)
    }

    /// Opens a freshly created file at the given [`Location`], skipping
    /// retained-cache lookup since the inode cannot have prior cached state.
    pub fn open_loc_created(&self, loc: Location) -> VfsResult<OpenResult> {
        if !self.is_valid() {
            return Err(VfsError::InvalidInput);
        }
        self._open_inner(loc, true)
    }

    /// Opens a file at the given path relative to the provided [`FsContext`].
    pub fn open(&self, context: &FsContext, path: impl AsRef<Path>) -> VfsResult<OpenResult> {
        self.open_with_groups(context, path, &[])
    }

    /// Opens the path using the supplied supplementary groups for setgid inheritance.
    pub fn open_with_groups(
        &self,
        context: &FsContext,
        path: impl AsRef<Path>,
        supplementary_groups: &[u32],
    ) -> VfsResult<OpenResult> {
        if !self.is_valid() {
            return Err(VfsError::InvalidInput);
        }

        let loc = match context.resolve_parent(path.as_ref()) {
            Ok((parent, name)) => {
                let mut loc = parent.open_file(
                    &name,
                    &axfs_ng_vfs::OpenOptions {
                        create: self.create,
                        create_new: self.create_new,
                        node_type: self.node_type,
                        permission: NodePermission::from_bits_truncate(self.mode as _),
                        user: self.user,
                        supplementary_groups,
                    },
                )?;
                if !self.no_follow {
                    loc = context
                        .with_current_dir(parent)?
                        .try_resolve_symlink(loc, &mut 0)?;
                } else if !self.path && !self.directory && loc.node_type() == NodeType::Symlink {
                    return Err(VfsError::FilesystemLoop);
                }
                loc
            }
            Err(VfsError::InvalidInput) => {
                // root directory
                context.root_dir().clone()
            }
            Err(err) => return Err(err),
        };
        self._open(loc)
    }

    pub(crate) fn to_flags(&self) -> VfsResult<FileFlags> {
        Ok(match (self.read, self.write, self.append) {
            (true, false, false) => FileFlags::READ,
            (false, true, false) => FileFlags::WRITE,
            (true, true, false) => FileFlags::READ | FileFlags::WRITE,
            (false, _, true) => FileFlags::WRITE | FileFlags::APPEND,
            (true, _, true) => FileFlags::READ | FileFlags::WRITE | FileFlags::APPEND,
            (false, false, false) => return Err(VfsError::InvalidInput),
        } | if self.path {
            FileFlags::PATH
        } else {
            FileFlags::empty()
        })
    }

    pub(crate) fn is_valid(&self) -> bool {
        if !self.read && !self.write && !self.append {
            return true;
        }
        match (self.write, self.append) {
            (true, false) => {}
            (false, false) => {
                if self.truncate || self.create || self.create_new {
                    return false;
                }
            }
            (_, true) => {
                if self.truncate && !self.create_new {
                    return false;
                }
            }
        }
        true
    }
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

const PAGE_SIZE: usize = 4096;

/// A single page-sized cache entry backed by a physical page.
#[derive(Debug)]
pub struct PageCache {
    addr: VirtAddr,
    dirty: bool,
    // Assigned on the first ELF snapshot and invalidated before mutable access.
    snapshot_id: Option<u64>,
    mapped: bool,
}

impl PageCache {
    fn new() -> VfsResult<Self> {
        let addr = global_allocator()
            .alloc_pages(1, PAGE_SIZE, UsageKind::PageCache)
            .inspect_err(|err| {
                warn!("Failed to allocate page cache: {:?}", err);
            })?;
        Ok(Self {
            addr: addr.into(),
            dirty: false,
            snapshot_id: None,
            mapped: false,
        })
    }

    fn alloc_contiguous(pages: usize) -> VfsResult<usize> {
        global_allocator()
            .alloc_pages(pages, PAGE_SIZE, UsageKind::PageCache)
            .map_err(|_| VfsError::NoMemory)
    }

    unsafe fn from_raw(addr: usize, dirty: bool) -> Self {
        Self {
            addr: VirtAddr::from(addr),
            dirty,
            snapshot_id: None,
            mapped: false,
        }
    }

    /// Returns the physical address of this page.
    pub fn paddr(&self) -> PhysAddr {
        virt_to_phys(self.addr)
    }

    /// Exposing a frame to a shared mapping allows writes outside the cache lock.
    pub fn mapping_paddr(&mut self) -> PhysAddr {
        self.mapped = true;
        self.paddr()
    }

    // Transfer the page's sole resource without running the single-frame
    // destructor. The receiver must return it as UsageKind::PageCache.
    #[cfg(feature = "ext4")]
    fn into_frame(self) -> usize {
        core::mem::ManuallyDrop::new(self).addr.as_usize()
    }

    fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.addr.as_ptr(), PAGE_SIZE) }
    }

    /// Marks this page as dirty so it will be flushed on eviction.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Returns a mutable slice over the page data.
    pub fn data(&mut self) -> &mut [u8] {
        self.snapshot_id = None;
        unsafe { core::slice::from_raw_parts_mut(self.addr.as_mut_ptr(), PAGE_SIZE) }
    }
}

impl Drop for PageCache {
    fn drop(&mut self) {
        if self.dirty {
            warn!("dirty page dropped without flushing");
        }
        global_allocator().dealloc_pages(self.addr.as_usize(), 1, UsageKind::PageCache);
    }
}

/// A file's private frames, without the cache, mappings or inode references.
/// The delayed inode owns the run exclusively. Keeping the addresses inline
/// avoids a second allocation and a filesystem -> page-cache lock inversion.
#[cfg(feature = "ext4")]
pub struct DetachedPages {
    frames: [usize; Self::CAPACITY],
    count: usize,
}

#[cfg(feature = "ext4")]
impl DetachedPages {
    const CAPACITY: usize = 4;

    fn take(map: &mut PageMap) -> Self {
        let mut pages = Self { frames: [0; Self::CAPACITY], count: map.count };
        for (slot, page) in pages.frames.iter_mut().zip(map.direct.drain(..)) {
            *slot = page.unwrap().into_frame();
        }
        map.count = 0;
        map.evict_cursor = 0;
        pages
    }

    fn frame_mut(&mut self, index: usize) -> &mut [u8] {
        let frame = self.frames[..self.count][index];
        // SAFETY: only counted frames are live. DetachedPages exclusively
        // owns these unmapped frames and the caller has an exclusive borrow.
        unsafe { core::slice::from_raw_parts_mut(frame as *mut u8, PAGE_SIZE) }
    }

    fn release_from(&mut self, first: usize) {
        if first == self.count { return; }
        global_allocator().dealloc_pages_4k_batch(
            &self.frames[first..self.count], UsageKind::PageCache,
        );
        self.count = first;
    }
}

#[cfg(feature = "ext4")]
impl lwext4_rust::StagedPages for DetachedPages {
    const GRANULARITY: usize = PAGE_SIZE;

    fn append_run(&mut self, offset: usize, other: &mut Self, len: usize) -> bool {
        if offset.div_ceil(PAGE_SIZE) != self.count || len.div_ceil(PAGE_SIZE) != other.count
            || len > Self::CAPACITY * PAGE_SIZE - offset
        {
            return false;
        }
        let tail = offset % PAGE_SIZE;
        if tail == 0 {
            let end = self.count + other.count;
            self.frames[self.count..end].copy_from_slice(&other.frames[..other.count]);
            self.count = end;
            other.count = 0;
            return true;
        }
        // Fill the partial tail first. For a crossing write, move each
        // incoming frame into the run after shifting its remaining bytes.
        let skip = (PAGE_SIZE - tail).min(len);
        self.frame_mut(offset / PAGE_SIZE)[tail..tail + skip]
            .copy_from_slice(&other.chunk(0)[..skip]);
        let mut left = len - skip;
        let mut used = 0;
        while left != 0 {
            let n = left.min(PAGE_SIZE);
            let local = n.min(tail);
            let index = self.count;
            self.frames[index] = other.frames[used];
            self.count += 1;
            used += 1;
            let dst = self.frame_mut(index);
            dst.copy_within(skip..skip + local, 0);
            if n > local {
                dst[local..n].copy_from_slice(&other.chunk(used * PAGE_SIZE)[..n - local]);
            }
            dst[n..].fill(0);
            left -= n;
        }
        other.frames.copy_within(used..other.count, 0);
        other.count -= used;
        true
    }

    fn chunk(&self, offset: usize) -> &[u8] {
        let frame = self.frames[..self.count][offset / PAGE_SIZE];
        // Only initialized, unmapped pages with no listeners are donated.
        // The run owns this frame until truncate or drop under the FS lock.
        let bytes = unsafe { core::slice::from_raw_parts(frame as *const u8, PAGE_SIZE) };
        &bytes[offset % PAGE_SIZE..]
    }

    fn truncate(&mut self, len: usize) {
        self.release_from(len.div_ceil(PAGE_SIZE));
    }
}

#[cfg(feature = "ext4")]
impl Drop for DetachedPages {
    fn drop(&mut self) {
        self.release_from(0);
    }
}

#[cfg(feature = "ext4")]
pub type InitialData = lwext4_rust::StagedData<DetachedPages>;

#[cfg(feature = "ext4")]
const INITIAL_LIMIT: usize = DetachedPages::CAPACITY * PAGE_SIZE;

// Only storage detached from an unpublished or retired inode enters
// these caches. They never accept PageMap pages, dirty data, references,
// or sharing metadata. SpinNoPreempt is a preemption guard on UP.
#[cfg(feature = "ext4")]
mod staged_storage {
    use super::*;
    use kspin::SpinNoPreempt;

    struct Stack<T, const N: usize> {
        entries: [Option<T>; N],
        len: usize,
    }

    impl<T, const N: usize> Stack<T, N> {
        const fn new() -> Self {
            Self { entries: [const { None }; N], len: 0 }
        }

        #[inline]
        fn pop(&mut self) -> Option<T> {
            self.len = self.len.checked_sub(1)?;
            self.entries[self.len].take()
        }

        #[inline]
        fn push(&mut self, item: T) {
            self.entries[self.len] = Some(item);
            self.len += 1;
        }
    }

    // Two byte size classes avoid retaining 2 KiB for a 1 KiB inode.
    // At most 3 MiB of byte storage and 4 MiB of frame storage.
    const BUFS: usize = 1024;
    const PAGES: usize = 1024;
    type Buffers = SpinNoPreempt<Stack<Vec<u8>, BUFS>>;
    static SMALL: Buffers = SpinNoPreempt::new(Stack::new());
    static LARGE: Buffers = SpinNoPreempt::new(Stack::new());
    static FRAMES: SpinNoPreempt<Stack<usize, PAGES>> = SpinNoPreempt::new(Stack::new());

    fn bin(size: usize) -> &'static Buffers {
        if size <= 1024 { &SMALL } else { &LARGE }
    }

    pub(super) fn bytes(size: usize) -> VfsResult<Vec<u8>> {
        let mut bytes = bin(size).lock().pop().unwrap_or_default();
        if bytes.len() < size {
            bytes.try_reserve_exact(size - bytes.len()).map_err(|_| VfsError::NoMemory)?;
        }
        // Reused bytes are initialized. Only the successfully copied
        // prefix is published by copy_initial, including on a short read.
        bytes.resize(size, 0);
        Ok(bytes)
    }

    pub(super) fn page() -> VfsResult<PageCache> {
        let frame = FRAMES.lock().pop();
        match frame {
            Some(addr) => Ok(PageCache {
                addr: addr.into(), dirty: false, mapped: false, snapshot_id: None,
            }),
            None => PageCache::new(),
        }
    }

    #[inline]
    pub(super) fn retire_bytes(buf: &mut Vec<u8>) -> bool {
        let mut stack = bin(buf.capacity()).lock();
        if stack.len == BUFS { return false; }
        stack.push(core::mem::take(buf));
        true
    }

    #[inline]
    pub(super) fn retire_frames(owner: &mut DetachedPages) -> bool {
        let mut stack = FRAMES.lock();
        if owner.count > PAGES - stack.len { return false; }
        for &addr in &owner.frames[..owner.count] { stack.push(addr); }
        owner.count = 0;
        true
    }

    // Never deallocate under the free-stack guard. Bound each acquisition
    // and each pass even if another task is still retiring files.
    pub(crate) fn drain_staged_storage() {
        for bin in [&SMALL, &LARGE] {
            for _ in 0..BUFS {
                let buf = bin.lock().pop();
                if buf.is_none() { break; }
                drop(buf);
            }
        }
        let mut frames = [0usize; 32];
        for _ in 0..PAGES.div_ceil(frames.len()) {
            let n = {
                let mut stack = FRAMES.lock();
                let n = stack.len.min(frames.len());
                for slot in &mut frames[..n] { *slot = stack.pop().unwrap(); }
                n
            };
            if n == 0 { break; }
            global_allocator().dealloc_pages_4k_batch(&frames[..n], UsageKind::PageCache);
        }
    }
}

#[cfg(feature = "ext4")]
pub(crate) use staged_storage::drain_staged_storage;

/// Bounded, per-mount overflow. A full batch, the last name in a directory,
/// sync or unmount returns storage to the existing allocators. No pathname,
/// inode, live reference or dirty writeback state survives in the batch.
#[cfg(feature = "ext4")]
#[derive(Default)]
pub struct RetiredData {
    bytes: Vec<Vec<u8>>,
    frames: Vec<usize>,
}

#[cfg(feature = "ext4")]
impl RetiredData {
    const BUFFERS: usize = 16;
    const FRAMES: usize = 32;

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.bytes.is_empty() && self.frames.is_empty()
    }

    #[cold]
    fn reserve<T>(v: &mut Vec<T>, n: usize) -> Result<(), ()> {
        v.try_reserve_exact(n).map_err(|_| ())
    }

    // Only unmapped, exclusively owned storage reaches this point. Failed
    // reservation leaves the payload intact for the normal destructor.
    #[inline(always)]
    fn collect(&mut self, data: &mut InitialData) -> Result<bool, ()> {
        match data {
            InitialData::Zero(_) => Ok(false),
            InitialData::Bytes(buf) => {
                if buf.capacity() == 0 { return Ok(false); }
                if buf.capacity() > PAGE_SIZE / 2 { return Err(()); }
                if staged_storage::retire_bytes(buf) { return Ok(false); }
                if self.bytes.capacity() == 0 {
                    Self::reserve(&mut self.bytes, Self::BUFFERS)?;
                }
                self.bytes.push(core::mem::take(buf));
                Ok(self.bytes.len() == Self::BUFFERS)
            }
            InitialData::Pages { owner, .. } => {
                if staged_storage::retire_frames(owner) { return Ok(false); }
                if self.frames.capacity() == 0 {
                    Self::reserve(&mut self.frames, Self::FRAMES)?;
                }
                let count = owner.count;
                // Always leave room for the largest donation. Transfer the
                // raw frames only after all fallible work has finished.
                for &frame in &owner.frames[..count] {
                    self.frames.push(frame);
                }
                owner.count = 0;
                Ok(self.frames.len() > Self::FRAMES - DetachedPages::CAPACITY)
            }
        }
    }
}

#[cfg(feature = "ext4")]
impl Drop for RetiredData {
    fn drop(&mut self) {
        if !self.bytes.is_empty() {
            axalloc::release_byte_batch(&mut self.bytes);
        }
        if !self.frames.is_empty() {
            global_allocator().dealloc_pages_4k_batch(&self.frames, UsageKind::PageCache);
        }
    }
}

/// Normally empty. Disposes of both a partial batch and an oversized or
/// unbatchable owner outside the filesystem and directory locks.
/// Stored behind `Option<Box<_>>` so the common no-spill unlink path only
/// initializes and drops a single nullable pointer.
#[cfg(feature = "ext4")]
#[derive(Default)]
pub(crate) struct Release(Option<alloc::boxed::Box<ReleaseInner>>);

#[cfg(feature = "ext4")]
#[derive(Default)]
struct ReleaseInner {
    batch: Option<RetiredData>,
    single: Option<InitialData>,
}

#[cfg(feature = "ext4")]
impl Release {
    #[inline(always)]
    pub(crate) fn retire(&mut self, batch: &mut RetiredData, data: &mut InitialData, last: bool) {
        // A zero run has nothing to donate. The last name must still
        // drain real owners accumulated from earlier files.
        if matches!(data, InitialData::Zero(_)) {
            if last && !batch.is_empty() {
                self.finish(batch);
            }
            return;
        }
        self.retire_storage(batch, data, last);
    }

    // Keep frame transfer, allocation and recycler bookkeeping off the
    // metadata-only path while preserving a single namespace lookup.
    #[inline(never)]
    fn retire_storage(&mut self, batch: &mut RetiredData, data: &mut InitialData, last: bool) {
        match batch.collect(data) {
            Ok(false) if !last => {}
            Ok(_) => self.finish(batch),
            Err(()) => self.unbatchable(batch, data),
        }
    }

    #[cold]
    #[inline(never)]
    fn finish(&mut self, batch: &mut RetiredData) {
        let inner = self.0.get_or_insert_with(Default::default);
        inner.batch = Some(core::mem::take(batch));
    }

    #[cold]
    #[inline(never)]
    fn unbatchable(&mut self, batch: &mut RetiredData, data: &mut InitialData) {
        let inner = self.0.get_or_insert_with(Default::default);
        inner.single = Some(core::mem::replace(data, InitialData::Bytes(Vec::new())));
        inner.batch = Some(core::mem::take(batch));
    }
}

/// A pooled open description needs no file inode or dentry until observed.
/// Parent references keep the original mount and path alive across chdir.
#[cfg(feature = "ext4")]
pub struct EphemeralFile {
    parent: Location,
    name: axfs_ng_vfs::FileName,
    id: u32,
    flags: FileFlags,
    offset: usize,
}

#[cfg(feature = "ext4")]
impl EphemeralFile {
    /// Move the resolved parent into the description. On a miss give it
    /// back to the ordinary open path without cloning either Arc.
    pub fn create(
        parent: Location, name: &str, options: &axfs_ng_vfs::OpenOptions,
        flags: FileFlags, generation: &'static AtomicU64,
    ) -> VfsResult<Result<Self, Location>> {
        if parent.is_mountpoint() || parent.is_root_of_mount() {
            return Ok(Err(parent));
        }
        let dir = parent.entry().as_dir()?;
        if dir.downcast_ref::<crate::fs::ext4::Inode>().is_none() {
            return Ok(Err(parent));
        }
        let Some((id, name)) = dir.create_ephemeral(name, options, generation)? else {
            return Ok(Err(parent));
        };
        Ok(Ok(Self { parent, name, id, flags, offset: 0 }))
    }

    /// Construct an `EphemeralFile` from an already-staged burst file when exiting
    /// a `CreateBurst` while the file is still open.
    #[inline]
    pub fn from_burst(
        parent: Location,
        name: axfs_ng_vfs::FileName,
        id: u32,
        flags: FileFlags,
        offset: usize,
    ) -> Self {
        Self { parent, name, id, flags, offset }
    }

    /// Caller verified root credentials and a newly created simple file.
    #[inline]
    pub fn try_create_irq_off(
        parent: Location, name: axfs_ng_vfs::NameKey<'_>, mode: NodePermission, gid: u32,
        flags: FileFlags, generation: &'static AtomicU64,
    ) -> Option<Self> {
        if parent.may_be_mountpoint() || parent.is_root_of_mount() { return None; }
        let dir = parent.entry().as_dir().ok()?;
        let inode = dir.downcast_ref::<crate::fs::ext4::Inode>()?;
        let epoch = inode.namespace_epoch_direct();
        let (id, name) = unsafe {
            dir.try_create_ephemeral_with(name, epoch, |component| {
                inode.try_create_ephemeral_direct(component, mode, gid, epoch, generation)
            })?
        };
        Some(Self { parent, name, id, flags, offset: 0 })
    }

    #[inline(always)]
    fn directory(parent: &Location) -> &crate::fs::ext4::Inode {
        // The immutable directory operations were checked at creation.
        parent.entry().as_dir().unwrap().downcast_ref().unwrap()
    }

    /// Under a UP interrupt guard, releasing this description cannot run
    /// the final directory or mount destructor if both have other owners.
    pub fn parent_is_shared(&self) -> bool {
        Arc::strong_count(self.parent.mountpoint()) > 1 && self.parent.entry().has_other_owner()
    }

    pub fn write_room(&self) -> usize {
        if self.flags.contains(FileFlags::WRITE) { INITIAL_LIMIT - self.offset } else { 0 }
    }

    /// Capture at most one bounded write before acquiring any file locks.
    pub fn prepare_write(
        src: &mut (impl Read + IoBuf), room: usize,
    ) -> VfsResult<Option<InitialData>> {
        let size = src.remaining();
        if size == 0 || size > room.min(INITIAL_LIMIT) {
            return Ok(None);
        }
        copy_initial(src, size).map(Some)
    }

    /// UP IRQ-off variant of `try_commit_zeroes` that avoids taking the ext4 spinlock.
    #[inline(always)]
    pub unsafe fn try_commit_zeroes_irq_off(&mut self, len: usize) -> bool {
        if len == 0 || len > self.write_room()
            || !unsafe { Self::directory(&self.parent).try_append_ephemeral_zeroes_irq_off(self.id, self.offset, len) }
        {
            return false;
        }
        self.offset += len;
        true
    }

    /// Consume only a verified zero run. A busy filesystem or a lost
    /// creator claim leaves both the shared offset and inode untouched.
    #[inline]
    pub fn try_commit_zeroes(&mut self, len: usize) -> bool {
        if len == 0 || len > self.write_room()
            || !Self::directory(&self.parent).try_append_ephemeral_zeroes(self.id, self.offset, len)
        {
            return false;
        }
        self.offset += len;
        true
    }

    pub fn commit_write(&mut self, data: InitialData) -> Result<usize, InitialData> {
        let n = data.len();
        if n == 0 {
            return Ok(0);
        }
        if n > self.write_room() {
            return Err(data);
        }
        Self::directory(&self.parent).write_ephemeral(self.id, self.offset, data)?;
        self.offset += n;
        Ok(n)
    }

    pub fn promote(self) -> File {
        let reference = axfs_ng_vfs::Reference::from_file_name(
            Some(self.parent.entry().clone()), self.name,
        );
        let entry = Self::directory(&self.parent).promote_ephemeral(self.id, reference);
        let loc = Location::new(self.parent.mountpoint().clone(), entry);
        let mut file = File::from_backend(OpenBackend::Lazy(loc, spin::Once::new()), self.flags);
        file.position = Some(Mutex::new(self.offset as u64));
        file
    }
}

#[cfg(feature = "ext4")]
impl File {
    pub fn replay_write(&self, data: InitialData) -> VfsResult<usize> {
        self.write(Replay { data: &data, offset: 0 })
    }
}

// A failed first-write claim must not read a second time from a possibly
// advancing or faulting source. Replay the copied prefix in one cached write.
#[cfg(feature = "ext4")]
struct Replay<'a> {
    data: &'a InitialData,
    offset: usize,
}

#[cfg(feature = "ext4")]
impl IoBuf for Replay<'_> {
    fn remaining(&self) -> usize {
        self.data.len() - self.offset
    }
}

#[cfg(feature = "ext4")]
impl Read for Replay<'_> {
    fn read(&mut self, out: &mut [u8]) -> axio::Result<usize> {
        let n = out.len().min(self.remaining());
        self.data.read(self.offset, &mut out[..n]);
        self.offset += n;
        Ok(n)
    }
}

#[cfg(feature = "ext4")]
fn copy_initial(mut src: impl Read + IoBuf, size: usize) -> VfsResult<InitialData> {
    if size <= PAGE_SIZE / 2 {
        // Match the byte budget for sub-page files instead of pinning a frame.
        let mut bytes = staged_storage::bytes(size)?;
        let n = src.read(&mut bytes)?;
        bytes.truncate(n);
        return Ok(InitialData::Bytes(bytes));
    }

    copy_pages(src, size)
}

#[cfg(feature = "ext4")]
fn copy_pages(mut src: impl Read + IoBuf, size: usize) -> VfsResult<InitialData> {
    let mut owner = DetachedPages { frames: [0; DetachedPages::CAPACITY], count: 0 };
    let mut len = 0;
    while len < size {
        let count = (size - len).min(PAGE_SIZE);
        // The new page is private until this read succeeds. A later fault
        // commits only the complete prefix and drops the failed page.
        let next = staged_storage::page().and_then(|mut page| {
            let n = src.read(&mut page.data()[..count])?;
            Ok((page, n))
        });
        let (mut page, n) = match next {
            Ok((_, 0)) => break,
            Ok(pair) => pair,
            Err(_) if len != 0 => break,
            Err(err) => return Err(err),
        };
        page.data()[n..].fill(0);
        owner.frames[owner.count] = page.into_frame();
        owner.count += 1;
        len += n;
        if n < count {
            break;
        }
    }
    Ok(InitialData::Pages { owner, len })
}

/// A shared mapping that can revoke a cached page on eviction.
pub trait MappingEviction: Send + Sync {
    /// Remove the translation if this mapping still owns it.
    fn evict(self: Arc<Self>, pn: u32);
}

enum EvictTarget {
    Callback(Box<dyn Fn(u32, &PageCache) + Send + Sync>),
    Mapping(Weak<dyn MappingEviction>),
}

impl EvictTarget {
    fn notify(&self, pn: u32, page: &PageCache) {
        match self {
            Self::Callback(callback) => callback(pn, page),
            Self::Mapping(weak) => {
                if let Some(mapping) = weak.upgrade() {
                    mapping.evict(pn);
                }
            }
        }
    }
}

struct EvictListener {
    listener: EvictTarget,
    link: LinkedListAtomicLink,
}

intrusive_adapter!(EvictListenerAdapter = Box<EvictListener>: EvictListener { link: LinkedListAtomicLink });

const DIRECT_PAGES: usize = 512;
static NEXT_SNAPSHOT_ID: AtomicU64 = AtomicU64::new(1);
const LEN_UNKNOWN: u64 = u64::MAX;

/// Sequential resident-frame cursor over a locked [`PageMap`].
pub struct ResidentFrames<'a> {
    direct: core::slice::IterMut<'a, Option<PageCache>>,
    overflow: &'a mut BTreeMap<u32, PageCache>,
    overflow_pn: u32,
}

impl ResidentFrames<'_> {
    /// Returns the next consecutive resident physical frame address, or `None`
    /// at the first missing page.
    #[inline(always)]
    pub fn next_frame(&mut self) -> Option<PhysAddr> {
        let paddr = if let Some(slot) = self.direct.next() {
            slot.as_mut().map(PageCache::mapping_paddr)
        } else {
            let pn = self.overflow_pn;
            if (pn as usize) < DIRECT_PAGES {
                return None;
            }
            self.overflow_pn = pn.checked_add(1)?;
            // Keep the overflow B-tree search off the direct-frame loop.
            PageMap::overflow_page(self.overflow, pn).map(PageCache::mapping_paddr)
        };
        #[cfg(feature = "profile")]
        if paddr.is_some() {
            crate::profile::inc_page_cache_hit();
        } else {
            crate::profile::inc_page_cache_miss();
        }
        paddr
    }
}

/// Exact content proof for consecutive 1 KiB blocks whose body repeats with
/// a 32-byte (4-word) period after a fixed header word. Built strictly during
/// write copies by comparing every 64-bit word in registers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RepeatContentProof {
    pub(crate) valid_start: u64,
    pub(crate) valid_end: u64,
    pub(crate) head: u64,
    pub(crate) period: [u64; 4],
}

/// Flat direct-indexed page map for the first 2 MiB (`pn < 512`) with a
/// `BTreeMap` overflow for larger offsets. Eliminates hashing and LRU list
/// splicing on the hot 1 KiB–4 KiB read/write path.
pub(crate) struct PageMap {
    direct: smallvec::SmallVec<[Option<PageCache>; 3]>,
    overflow: BTreeMap<u32, PageCache>,
    count: usize,
    cap: Option<usize>,
    evict_cursor: usize,
    repeat_proof: Option<RepeatContentProof>,
}

impl PageMap {
    fn new(cap: usize) -> Self {
        Self {
            direct: smallvec::SmallVec::new(),
            overflow: BTreeMap::new(),
            count: 0,
            cap: Some(cap),
            evict_cursor: 0,
            repeat_proof: None,
        }
    }

    fn new_unbounded() -> Self {
        Self {
            direct: smallvec::SmallVec::new(),
            overflow: BTreeMap::new(),
            count: 0,
            cap: None,
            evict_cursor: 0,
            repeat_proof: None,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.count
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.cap.is_some_and(|c| self.count >= c)
    }

    #[inline(always)]
    fn get_mut(&mut self, pn: u32) -> Option<&mut PageCache> {
        let idx = pn as usize;
        // Pick the storage once for both the length and the data pointer.
        // put() never grows the direct array past DIRECT_PAGES.
        if self.direct.spilled() {
            let slots = self.direct.as_mut_slice();
            if idx < slots.len() {
                return slots[idx].as_mut();
            }
        } else if idx < self.direct.inline_size() {
            return self.direct.get_mut(idx)?.as_mut();
        }
        if idx < DIRECT_PAGES { return None; }
        Self::overflow_page(&mut self.overflow, pn)
    }

    // Keep the tree walk out of the direct-indexed resident path.
    #[inline(never)]
    fn overflow_page(tree: &mut BTreeMap<u32, PageCache>, pn: u32) -> Option<&mut PageCache> {
        tree.get_mut(&pn)
    }

    fn put(&mut self, pn: u32, page: PageCache) {
        let idx = pn as usize;
        if idx < DIRECT_PAGES {
            if self.direct.len() <= idx {
                self.direct.resize_with(idx + 1, || None);
            }
            if self.direct[idx].replace(page).is_none() {
                self.count += 1;
            }
        } else if self.overflow.insert(pn, page).is_none() {
            self.count += 1;
        }
    }

    fn pop(&mut self, pn: u32) -> Option<PageCache> {
        let idx = pn as usize;
        let removed = if idx < DIRECT_PAGES {
            self.direct.get_mut(idx).and_then(Option::take)
        } else {
            self.overflow.remove(&pn)
        };
        if removed.is_some() {
            self.count -= 1;
        }
        removed
    }

    fn peek_victim(&self) -> Option<u32> {
        if self.count == 0 {
            return None;
        }
        let dlen = self.direct.len();
        if dlen > 0 {
            let start = self.evict_cursor % dlen;
            for off in 0..dlen {
                let idx = (start + off) % dlen;
                if self.direct[idx].is_some() {
                    return Some(idx as u32);
                }
            }
        }
        self.overflow.keys().next().copied()
    }

    fn pop_victim(&mut self) -> Option<(u32, PageCache)> {
        let pn = self.peek_victim()?;
        if (pn as usize) < DIRECT_PAGES {
            self.evict_cursor = (pn as usize + 1) % DIRECT_PAGES;
        }
        self.pop(pn).map(|page| (pn, page))
    }

    /// Returns all dirty page numbers in ascending order.
    fn dirty_pages(&self) -> Vec<u32> {
        let mut dirty = Vec::new();
        for (idx, slot) in self.direct.iter().enumerate() {
            if let Some(page) = slot
                && page.dirty
            {
                dirty.push(idx as u32);
            }
        }
        for (&pn, page) in &self.overflow {
            if page.dirty {
                dirty.push(pn);
            }
        }
        dirty
    }

    fn keys_gt(&self, threshold: u32) -> Vec<u32> {
        let mut keys = Vec::new();
        let start = (threshold as usize).saturating_add(1);
        if start < self.direct.len() {
            for idx in start..self.direct.len() {
                if self.direct[idx].is_some() {
                    keys.push(idx as u32);
                }
            }
        }
        for &pn in self.overflow.keys() {
            if pn > threshold {
                keys.push(pn);
            }
        }
        keys
    }

    /// Final unlink without open or mapped users. Transfer frame ownership
    /// directly to the allocator in bounded batches, bypassing dirty writeback.
    #[cfg(feature = "ext4")]
    fn discard_unlinked(&mut self) {
        // The common single-page file needs neither a batch nor a tree walk.
        if self.direct.len() == 1 && self.count == 1 && self.overflow.is_empty() {
            let mut page = self.direct.pop().unwrap().unwrap();
            page.dirty = false;
            self.count = 0;
            self.evict_cursor = 0;
            return;
        }
        let mut batch = [0usize; 16];
        let mut used = 0;
        let pages = self.direct.drain(..).flatten()
            .chain(core::mem::take(&mut self.overflow).into_values());
        for page in pages {
            batch[used] = page.into_frame();
            used += 1;
            if used == batch.len() {
                global_allocator().dealloc_pages_4k_batch(&batch, UsageKind::PageCache);
                used = 0;
            }
        }
        if used != 0 {
            global_allocator().dealloc_pages_4k_batch(&batch[..used], UsageKind::PageCache);
        }
        self.count = 0;
        self.evict_cursor = 0;
        self.repeat_proof = None;
    }

    fn clear(&mut self) {
        self.direct.clear();
        self.overflow.clear();
        self.count = 0;
        self.evict_cursor = 0;
        self.repeat_proof = None;
    }
}

// Only the mount holds a strong reference while a mapping is active. Removing
// its slot on mutation prevents an old mapping from returning obsolete pages.
#[cfg(feature = "ext4")]
pub(crate) type ClosedMapping = Mutex<Option<PageMap>>;

#[cfg(feature = "ext4")]
#[derive(Default)]
enum MappingReuse {
    #[default]
    Unused,
    ReadOnly(Weak<ClosedMapping>),
    Disabled,
}

// A shared mapping may become writable later through mprotect. Keep this
// state for the cache lifetime, just like MappingReuse::Disabled.
#[cfg(feature = "ext4")]
const MAPPING_MAY_WRITE: u8 = 2;

pub(crate) struct CachedFileShared {
    // Only MemoryFs inodes own this state. None inside the mutex means that
    // mmap or non-streaming I/O has permanently taken over the frames.
    memory: Option<Box<Mutex<Option<DirectMemFile>>>>,
    #[cfg(all(feature = "ext4", feature = "times"))]
    pub(crate) close_times: kspin::SpinNoPreempt<(Option<core::time::Duration>, core::time::Duration)>,
    #[cfg(feature = "ext4")]
    mapping_reuse: Mutex<MappingReuse>,
    // Published only after leaving Unused. Write mappings must still
    // take the locks to revoke a previously read-only reuse decision.
    #[cfg(feature = "ext4")]
    mapping_prepared: AtomicU8,
    // Delayed ext4 inodes have a mount-wide cache identity, including after
    // materialization. Their metadata readers can sample cached_len directly.
    #[cfg(feature = "ext4")]
    indexed: bool,
    page_cache: Mutex<PageMap>,
    evict_listeners: Mutex<LinkedList<EvictListenerAdapter>>,
    cached_len: AtomicU64,
    on_disk_len: AtomicU64,
}

// Small tmpfs files start with page-sized runs. Grow through a 2-page
// run, then keep 4-page runs aligned to their logical file offsets.
const MEM_CHUNK: usize = 4 * PAGE_SIZE;

#[inline(always)]
fn memory_run_at(pos: usize) -> (usize, usize, usize) {
    if pos >= MEM_CHUNK {
        (2 + pos / MEM_CHUNK, pos % MEM_CHUNK, MEM_CHUNK)
    } else if pos >= 2 * PAGE_SIZE {
        (2, pos - 2 * PAGE_SIZE, 2 * PAGE_SIZE)
    } else {
        (pos / PAGE_SIZE, pos % PAGE_SIZE, PAGE_SIZE)
    }
}

struct MemRun {
    base: usize,
    pages: usize,
}

impl Drop for MemRun {
    fn drop(&mut self) {
        if self.pages != 0 {
            global_allocator().dealloc_pages(self.base, self.pages, UsageKind::PageCache);
        }
    }
}

#[derive(Default)]
struct DirectMemFile {
    runs: Vec<MemRun>,
    len: usize,
}

impl DirectMemFile {
    // Mutating copies only target unpublished bytes after EOF. A fault leaves
    // both the open description position and the inode length unchanged.
    fn copy(&mut self, mut pos: usize, count: usize, write: bool,
            mut transfer: impl FnMut(usize, &mut [u8]) -> bool) -> bool {
        let (first, within, size) = memory_run_at(pos);
        if let Some(run) = self.runs.get(first)
            && count <= size - within
        {
            // SAFETY: pinned by the inode mutex, single-run fast path.
            let bytes = unsafe {
                core::slice::from_raw_parts_mut((run.base + within) as *mut u8, count)
            };
            return transfer(0, bytes);
        }
        let mut done = 0;
        while done < count {
            let (index, within, size) = memory_run_at(pos);
            if index == self.runs.len() {
                if !write || self.runs.try_reserve(1).is_err() { return false; }
                let pages = size / PAGE_SIZE;
                // Zero even the unpublished tail before a fallible user copy.
                let Some(base) = global_allocator()
                    .alloc_zeroed_splittable_pages(pages, UsageKind::PageCache)
                else { return false };
                self.runs.push(MemRun { base, pages });
            }
            let n = (size - within).min(count - done);
            // SAFETY: pinned by the inode mutex, never mapped into user space
            // before the one-way handoff to PageMap.
            let bytes = unsafe {
                core::slice::from_raw_parts_mut((self.runs[index].base + within) as *mut u8, n)
            };
            if !transfer(done, bytes) { return false; }
            pos += n;
            done += n;
        }
        true
    }

    fn into_pages(self, pages: &mut PageMap) {
        let mut pn = 0usize;
        for mut run in self.runs {
            while run.pages != 0 && pn * PAGE_SIZE < self.len {
                let mut page = PageCache {
                    addr: run.base.into(), dirty: false, snapshot_id: None, mapped: false,
                };
                run.base += PAGE_SIZE;
                run.pages -= 1;
                let valid = (self.len - pn * PAGE_SIZE).min(PAGE_SIZE);
                page.data()[valid..].fill(0);
                pages.put(pn as u32, page);
                pn += 1;
            }
        }
    }
}

impl CachedFileShared {
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "ext4")]
            mapping_reuse: Mutex::new(MappingReuse::Unused),
            #[cfg(feature = "ext4")]
            mapping_prepared: AtomicU8::new(0),
            #[cfg(feature = "ext4")]
            indexed: false,
            #[cfg(all(feature = "ext4", feature = "times"))]
            close_times: Default::default(),
            memory: None,
            page_cache: Mutex::new(PageMap::new(1024)),
            evict_listeners: Mutex::new(LinkedList::default()),
            cached_len: AtomicU64::new(LEN_UNKNOWN),
            on_disk_len: AtomicU64::new(LEN_UNKNOWN),
        }
    }

    #[cfg(feature = "ext4")]
    pub(crate) fn new_delayed(empty: bool) -> Self {
        let mut shared = Self::new();
        shared.indexed = true;
        if empty {
            *shared.cached_len.get_mut() = 0;
            *shared.on_disk_len.get_mut() = 0;
        }
        shared
    }

    pub fn new_unbounded() -> Self {
        Self {
            #[cfg(feature = "ext4")]
            mapping_reuse: Mutex::new(MappingReuse::Unused),
            #[cfg(feature = "ext4")]
            mapping_prepared: AtomicU8::new(0),
            #[cfg(feature = "ext4")]
            indexed: false,
            #[cfg(all(feature = "ext4", feature = "times"))]
            close_times: Default::default(),
            memory: None,
            page_cache: Mutex::new(PageMap::new_unbounded()),
            evict_listeners: Mutex::new(LinkedList::default()),
            cached_len: AtomicU64::new(LEN_UNKNOWN),
            on_disk_len: AtomicU64::new(LEN_UNKNOWN),
        }
    }

    #[cfg(feature = "ext4")]
    fn can_retain(&self) -> bool {
        self.evict_listeners.lock().is_empty()
    }

    /// Returns the current number of cached pages in this file.
    #[cfg(feature = "ext4")]
    pub(crate) fn page_count(&self) -> usize {
        self.page_cache.lock().len()
    }

    /// Discard all cached pages without writing back (used when an inode is unlinked).
    #[cfg(feature = "ext4")]
    pub(crate) fn discard_dirty(mut self: Arc<Self>) {
        // Final unlink already removed the index and its weak reference.
        // A writeback snapshot can still share the cache. In that case,
        // serialize with it and reset lengths as well as the page map.
        if let Some(cache) = Arc::get_mut(&mut self) {
            cache.page_cache.get_mut().discard_unlinked();
        } else {
            let mut guard = self.page_cache.lock();
            guard.discard_unlinked();
            self.cached_len.store(0, Ordering::Release);
            self.on_disk_len.store(0, Ordering::Release);
        }
    }

    // A complete, dirty, unmapped initial image can become the delayed
    // inode's backing. Both close and eviction use the same eligibility rules.
    #[cfg(feature = "ext4")]
    fn transferable_len(&self, map: &PageMap) -> Option<usize> {
        let len = self.cached_len.load(Ordering::Acquire);
        if len == 0 || len > (DetachedPages::CAPACITY * PAGE_SIZE) as u64
            || self.on_disk_len.load(Ordering::Acquire) != 0
        {
            return None;
        }
        let len = len as usize;
        let pages = len.div_ceil(PAGE_SIZE);
        // Keep the existing logical byte limit. Never pin more physical
        // memory than the corresponding power-of-two heap allocation.
        if pages * PAGE_SIZE > len.next_power_of_two()
            || map.count != pages || map.direct.len() != pages
            || !map.direct.iter().all(|p| p.as_ref().is_some_and(|p| p.dirty && !p.mapped))
        {
            return None;
        }
        Some(len)
    }

    #[cfg(feature = "ext4")]
    pub(crate) fn donate_on_eviction(
        self: &Arc<Self>, fs: &crate::fs::ext4::Ext4Filesystem, ino: u32,
    ) -> bool {
        if !self.indexed || Arc::strong_count(self) != 1 {
            return false;
        }
        let mut map = self.page_cache.lock();
        let Some(len) = self.transferable_len(&map) else { return false };
        if !self.can_retain() {
            return false;
        }
        // A racing open through the weak index will see either the original
        // map or an empty map with a readable backing of the same length.
        if !fs.stage_pages(ino, len, || DetachedPages::take(&mut map)) {
            return false;
        }
        self.on_disk_len.store(len as u64, Ordering::Release);
        true
    }

    /// Flush dirty pages and any deferred length extension to ext4 while
    /// keeping clean pages resident for subsequent opens/reads.
    #[cfg(feature = "ext4")]
    pub(crate) fn flush_dirty_ext4(
        &self,
        ext4_fs: &crate::fs::ext4::Ext4Filesystem,
        ino: u32,
    ) -> VfsResult<()> {
        let mut guard = self.page_cache.lock();
        let dirty = guard.dirty_pages();
        let cached_len = self.cached_len.load(Ordering::Acquire);
        let on_disk_len = self.on_disk_len.load(Ordering::Acquire);
        let needs_extend = cached_len != LEN_UNKNOWN
            && (on_disk_len == LEN_UNKNOWN || cached_len > on_disk_len);
        if dirty.is_empty() && !needs_extend {
            return Ok(());
        }

        let len = if cached_len != LEN_UNKNOWN {
            cached_len
        } else {
            ext4_fs.lock().length(ino).unwrap_or(0)
        };

        // Ensure on-disk inode size covers `len` before write_on_close writes
        // data blocks (lwext4's write_on_close expects the inode to be extended).
        if needs_extend {
            ext4_fs.ensure_len_raw(ino, len)?;
        }

        const MAX_BATCH: usize = 128;
        let mut buffer = Vec::new();
        let limit = dirty.len().min(MAX_BATCH);
        let batch = if limit > 1 && buffer.try_reserve_exact(limit * PAGE_SIZE).is_ok() {
            limit
        } else {
            1
        };

        let mut max_written_end = if needs_extend {
            len
        } else if on_disk_len == LEN_UNKNOWN {
            0
        } else {
            on_disk_len
        };
        let mut pending = dirty.as_slice();
        while let Some((&first, _)) = pending.split_first() {
            let mut count = 1;
            while count < pending.len()
                && count < batch
                && pending[count] - first == count as u32
            {
                count += 1;
            }
            let offset = u64::from(first) * PAGE_SIZE as u64;
            let bytes = len.saturating_sub(offset).min((count * PAGE_SIZE) as u64) as usize;
            if bytes != 0 {
                let source = if count == 1 {
                    guard.get_mut(first).unwrap().data()
                } else {
                    buffer.clear();
                    for &pn in &pending[..count] {
                        buffer.extend_from_slice(guard.get_mut(pn).unwrap().data());
                    }
                    buffer.as_slice()
                };
                let written = ext4_fs.write_bytes_on_close(ino, &source[..bytes], offset)?;
                if written != bytes {
                    return Err(VfsError::Io);
                }
                max_written_end = max_written_end.max(offset + bytes as u64);
            }
            pending = &pending[count..];
        }

        if len > max_written_end {
            ext4_fs.ensure_len_raw(ino, len)?;
            max_written_end = len;
        }

        let listeners = self.evict_listeners.lock();
        let has_listeners = !listeners.is_empty();
        for &pn in &dirty {
            if let Some(page) = guard.get_mut(pn) {
                if has_listeners {
                    for listener in listeners.iter() {
                        listener.listener.notify(pn, page);
                    }
                }
                page.dirty = false;
            }
        }
        drop(listeners);

        self.on_disk_len.store(max_written_end.max(len), Ordering::Release);
        Ok(())
    }
}

/// A file handle with an LRU page cache for buffered I/O.
pub struct CachedFile {
    // Only delayed ext4 opens already resolved by get_or_create. Keep the
    // typed inode on this handle, never in the shared cache retained by
    // the mount. Drop the extra reference before the owning Location.
    #[cfg(feature = "ext4")]
    staged: Option<Arc<crate::fs::ext4::Inode>>,
    inner: Location,
    shared: Arc<CachedFileShared>,
    in_memory: bool,
    // Only this closing handle gave its pages to the delayed inode.
    #[cfg(all(feature = "ext4", feature = "times"))]
    transferred: bool,
}

impl Clone for CachedFile {
    fn clone(&self) -> Self {
        Self {
            #[cfg(feature = "ext4")]
            staged: self.staged.clone(),
            inner: self.inner.clone(),
            shared: self.shared.clone(),
            in_memory: self.in_memory,
            #[cfg(all(feature = "ext4", feature = "times"))]
            transferred: false,
        }
    }
}

enum FileUserData {
    Weak(Weak<CachedFileShared>),
    Strong(Arc<CachedFileShared>),
}

impl FileUserData {
    pub fn get(&self) -> Option<Arc<CachedFileShared>> {
        match self {
            FileUserData::Weak(weak) => weak.upgrade(),
            FileUserData::Strong(strong) => Some(strong.clone()),
        }
    }
}

impl CachedFile {
    #[cfg(all(feature = "ext4", feature = "times"))]
    pub(crate) fn close_shared(&self) -> &Arc<CachedFileShared> {
        &self.shared
    }

    // The caller holds retained_io and has ruled out eviction listeners.
    #[cfg(all(feature = "ext4", feature = "times"))]
    pub(crate) fn transfer_on_close(
        &mut self, fs: &crate::fs::ext4::Ext4Filesystem, ino: u32,
        atime: Option<core::time::Duration>, mtime: core::time::Duration,
    ) -> bool {
        if !self.shared.indexed || Arc::strong_count(&self.shared) != 1 {
            return false;
        }
        let mut map = self.shared.page_cache.lock();
        let Some(len) = self.shared.transferable_len(&map) else { return false };
        self.transferred = fs.stage_closed(ino, &self.shared, len, atime, mtime, || {
            DetachedPages::take(&mut map)
        });
        self.transferred
    }

    /// A concurrent open can already have installed a cache between namespace
    /// publication and the creating descriptor's first I/O.
    pub fn new_fresh(location: Location) -> Self {
        Self::get_or_create(location)
    }

    /// Returns an existing cached file for `location`, or creates a new one.
    pub fn get_or_create(location: Location) -> Self {
        #[cfg(feature = "ext4")]
        if let Ok(inode)=location.entry().downcast::<crate::fs::ext4::Inode>()
            && let Some(shared)=inode.delayed_cache() {
            return Self {
                staged: Some(inode),
                inner: location, shared, in_memory: false,
                #[cfg(feature = "times")]
                transferred: false,
            };
        }
        if location.node_type() == NodeType::RegularFile
            && location.flags().contains(NodeFlags::DIRECT_MEMORY)
            && let Ok(file) = location.entry().as_file()
            && let Some(storage) = file.inner().memory_storage()
        {
            let shared = storage.lock().get_or_insert_with(|| {
                let mut shared = CachedFileShared::new_unbounded();
                shared.memory = Some(Box::new(Mutex::new(Some(DirectMemFile::default()))));
                shared
            });
            return Self {
                #[cfg(feature = "ext4")]
                staged: None,
                inner: location, shared, in_memory: true,
                #[cfg(all(feature = "ext4", feature = "times"))]
                transferred: false,
            };
        }
        let in_memory = location.filesystem().name() == "tmpfs";

        let local = location.user_data().get::<FileUserData>().and_then(|data| data.get());
        let shared = if let Some(shared) = local {
            shared
        } else {
            #[cfg(feature = "ext4")]
            let retained = if !in_memory {
                location
                    .entry()
                    .downcast::<crate::fs::ext4::Inode>()
                    .ok()
                    .and_then(|inode| inode.get_retained())
            } else {
                None
            };
            #[cfg(not(feature = "ext4"))]
            let retained: Option<Arc<CachedFileShared>> = None;

            // Retained writeback may sleep. Only lock dentry user data after
            // that lookup, and account for concurrent opens before publishing.
            let mut guard = location.user_data();
            if let Some(shared) = guard.get::<FileUserData>().and_then(|data| data.get()) {
                shared
            } else {
                let (shared, user_data) = if let Some(shared) = retained {
                    let user_data = FileUserData::Weak(Arc::downgrade(&shared));
                    (shared, user_data)
                } else if in_memory {
                    let shared = Arc::new(CachedFileShared::new_unbounded());
                    (shared.clone(), FileUserData::Strong(shared))
                } else {
                    let shared = Arc::new(CachedFileShared::new());
                    let user_data = FileUserData::Weak(Arc::downgrade(&shared));
                    (shared, user_data)
                };
                guard.insert(user_data);
                shared
            }
        };

        Self {
            #[cfg(feature = "ext4")]
            staged: None,
            inner: location,
            shared,
            in_memory,
            #[cfg(all(feature = "ext4", feature = "times"))]
            transferred: false,
        }
    }

    // Publish the paged representation under the same inode lock used by
    // all direct opens. The ordinary cache lock is never taken on direct I/O.
    fn materialize_memory(&self) {
        if let Some(memory) = &self.shared.memory {
            let mut state = memory.lock();
            if let Some(data) = state.take() {
                data.into_pages(&mut self.shared.page_cache.lock());
            }
        }
    }

    /// Returns `true` if both handles refer to the same shared state.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Returns `true` if this file is backed by an in-memory filesystem (e.g. tmpfs).
    pub fn in_memory(&self) -> bool {
        self.in_memory
    }

    /// Reuse clean frames across consecutive read-only shared mappings.
    pub fn prepare_shared_mapping(&self, _file_flags: FileFlags) {
        if self.in_memory { self.materialize_memory(); }
        #[cfg(feature = "ext4")]
        {
            if !_file_flags.contains(FileFlags::WRITE)
                && self.shared.mapping_prepared.load(Ordering::Acquire) != 0
            {
                return;
            }
            let mut pages = self.shared.page_cache.lock();
            let mut reuse = self.shared.mapping_reuse.lock();
            if _file_flags.contains(FileFlags::WRITE) {
                // Stores through an exposed frame bypass descriptor writes.
                pages.repeat_proof = None;
                *reuse = MappingReuse::Disabled;
            } else if matches!(*reuse, MappingReuse::Unused) && pages.is_empty() {
                if let Ok(inode) = self.inner.entry().downcast::<crate::fs::ext4::Inode>() {
                    let slot = inode.mapping_slot();
                    if let Some(saved) = slot.lock().take() {
                        *pages = saved;
                    }
                    *reuse = MappingReuse::ReadOnly(Arc::downgrade(&slot));
                }
            }
            if !matches!(*reuse, MappingReuse::Unused) {
                let state = if matches!(*reuse, MappingReuse::Disabled) { MAPPING_MAY_WRITE } else { 1 };
                self.shared.mapping_prepared.store(state, Ordering::Release);
            }
        }
    }

    /// Registers a listener that is called when a page is evicted from cache.
    ///
    /// Returns a handle that can later be passed to
    /// [`remove_evict_listener`](Self::remove_evict_listener).
    pub fn add_evict_listener<F>(&self, listener: F) -> usize
    where
        F: Fn(u32, &PageCache) + Send + Sync + 'static,
    {
        self.register_evict_target(EvictTarget::Callback(Box::new(listener)))
    }

    /// Keep a weak mapping directly in the listener node. This needs no
    /// separately allocated closure and cannot keep a dead mapping alive.
    pub fn add_mapping_listener(&self, mapping: Weak<dyn MappingEviction>) -> usize {
        self.register_evict_target(EvictTarget::Mapping(mapping))
    }

    fn register_evict_target(&self, listener: EvictTarget) -> usize {
        let pointer = Box::new(EvictListener {
            listener,
            link: LinkedListAtomicLink::new(),
        });
        let handle = pointer.as_ref() as *const EvictListener as usize;
        self.shared.evict_listeners.lock().push_back(pointer);
        handle
    }

    /// # Safety
    /// The handle must be valid, that means:
    /// - It must be returned by either listener registration method on this cache.
    /// - It must not be removed by a previous call to `remove_evict_listener`.
    pub unsafe fn remove_evict_listener(&self, handle: usize) {
        let mut guard = self.shared.evict_listeners.lock();
        let mut cursor = unsafe { guard.cursor_mut_from_ptr(handle as *const EvictListener) };
        cursor.remove();
    }

    #[inline]
    fn ensure_lengths(&self, file: &FileNode) -> VfsResult<(u64, u64)> {
        let cached = self.shared.cached_len.load(Ordering::Acquire);
        if cached != LEN_UNKNOWN {
            let on_disk = self.shared.on_disk_len.load(Ordering::Acquire);
            return Ok((cached, if on_disk == LEN_UNKNOWN { cached } else { on_disk }));
        }
        let len = file.len()?;
        let _ = self.shared.cached_len.compare_exchange(
            LEN_UNKNOWN,
            len,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _ = self.shared.on_disk_len.compare_exchange(
            LEN_UNKNOWN,
            len,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let cached = self.shared.cached_len.load(Ordering::Acquire);
        let on_disk = self.shared.on_disk_len.load(Ordering::Acquire);
        Ok((cached, if on_disk == LEN_UNKNOWN { cached } else { on_disk }))
    }

    fn evict_cache(&self, file: &FileNode, pn: u32, page: &mut PageCache) -> VfsResult<()> {
        for listener in self.shared.evict_listeners.lock().iter() {
            listener.listener.notify(pn, page);
        }
        if page.dirty {
            let page_start = pn as u64 * PAGE_SIZE as u64;
            let (cached_len, _) = self.ensure_lengths(file)?;
            let len = (cached_len.saturating_sub(page_start)).min(PAGE_SIZE as u64) as usize;
            if len > 0 {
                if file.write_at(&page.data()[..len], page_start)? != len {
                    return Err(VfsError::Io);
                }
                let written_end = page_start + len as u64;
                self.shared.on_disk_len.fetch_max(written_end, Ordering::AcqRel);
            }
            page.dirty = false;
        }
        Ok(())
    }

    #[inline]
    fn visit_page<R>(
        &self,
        file: &FileNode,
        cache: &mut PageMap,
        pn: u32,
        readahead: bool,
        f: impl FnOnce(&mut PageCache, Option<(u32, PageCache)>) -> VfsResult<R>,
    ) -> VfsResult<R> {
        if let Some(page) = cache.get_mut(pn) {
            #[cfg(feature = "profile")]
            crate::profile::inc_page_cache_hit();
            return f(page, None);
        }
        let (page, evicted) = self.load_missing_page(file, cache, pn, readahead)?;
        f(page, evicted)
    }

    // The requested page is absent and the caller holds the page-map lock.
    // Only prefetch complete disk pages after a sequential access. Do not
    // evict, replace dirty data, or publish a short or failed speculative read.
    fn try_readahead(&self, file: &FileNode, cache: &mut PageMap, pn: u32) -> bool {
        const WINDOW: usize = 8;
        let disk = self.shared.on_disk_len.load(Ordering::Acquire);
        if disk == LEN_UNKNOWN || pn == 0 || cache.get_mut(pn - 1).is_none()
            || file.filesystem().name() != "ext4"
        {
            return false;
        }
        self.read_cache_run(file, cache, pn, disk, WINDOW)
    }

    /// On a cold read-only executable fault, include nearby pages on
    /// either side. Leave page table permissions and partial pages to the
    /// normal fault path. A failed speculative read publishes nothing.
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    pub fn read_around_exec(&self, offset: u64) {
        const WINDOW: u32 = 16;
        if self.in_memory { return; }
        let Ok(file) = self.inner.entry().as_file() else { return };
        if file.filesystem().name() != "ext4" { return; }
        let Ok(pn) = u32::try_from(offset / PAGE_SIZE as u64) else { return };
        let mut cache = self.shared.page_cache.lock();
        let disk = self.shared.on_disk_len.load(Ordering::Acquire);
        if disk == LEN_UNKNOWN || disk / PAGE_SIZE as u64 <= u64::from(pn)
            || cache.get_mut(pn).is_some()
        {
            return;
        }
        let mut first = pn;
        let start = pn & !(WINDOW - 1);
        while first > start && cache.get_mut(first - 1).is_none() { first -= 1; }
        let mut last = pn;
        let end = (start | (WINDOW - 1)).min((disk / PAGE_SIZE as u64 - 1).min(u32::MAX as u64) as u32);
        while last < end && cache.get_mut(last + 1).is_none() { last += 1; }
        let room = cache.cap.map_or(WINDOW as usize, |c| c.saturating_sub(cache.len()));
        let n = ((last - first + 1) as usize).min(room);
        if n >= 2 {
            let n = 1u32 << n.ilog2();
            let base = first.max(pn.saturating_sub(n / 2)).min(last - (n - 1));
            self.read_cache_run(file, &mut cache, base, disk, n as usize);
        }
    }

    /// Warm whole pages of a moderately sized ext4 ELF file into `PageCache`
    /// on first load so subsequent faults do not trigger cold disk reads.
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    pub fn warm_elf_pages(&self) {
        const MAX_WARM_BYTES: u64 = 2 * 1024 * 1024;
        const CHUNK_PAGES: usize = 128;
        if self.in_memory {
            return;
        }
        let Ok(file) = self.inner.entry().as_file() else { return };
        if file.filesystem().name() != "ext4" {
            return;
        }
        let mut cache = self.shared.page_cache.lock();
        let disk = self.shared.on_disk_len.load(Ordering::Acquire);
        if disk == LEN_UNKNOWN || disk == 0 || disk > MAX_WARM_BYTES {
            return;
        }
        let total_pages = (disk / PAGE_SIZE as u64) as u32;
        let mut pn = 0u32;
        while pn < total_pages {
            if cache.get_mut(pn).is_some() {
                pn += 1;
                continue;
            }
            if !self.read_cache_run(file, &mut cache, pn, disk, CHUNK_PAGES) {
                pn += 1;
            }
        }
    }

    fn read_cache_run(
        &self, file: &FileNode, cache: &mut PageMap, pn: u32, disk: u64, window: usize,
    ) -> bool {
        let start = u64::from(pn) * PAGE_SIZE as u64;
        let room = cache.cap.map_or(window, |cap| cap.saturating_sub(cache.len()));
        let limit = window.min(room)
            .min((disk.saturating_sub(start) / PAGE_SIZE as u64) as usize)
            .min((u32::MAX - pn) as usize + 1);
        let mut count = 1;
        while count < limit && cache.get_mut(pn + count as u32).is_none() {
            count += 1;
        }
        if count < 2 {
            return false;
        }
        let count = 1usize << count.ilog2();
        let Some(base) = global_allocator().alloc_splittable_pages(count, UsageKind::PageCache)
            else { return false };
        let size = count * PAGE_SIZE;
        // SAFETY: these frames belong exclusively to this unpublished run.
        let bytes = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, size) };
        if file.read_at(bytes, start) != Ok(size) {
            global_allocator().dealloc_pages(base, count, UsageKind::PageCache);
            return false;
        }
        for i in 0..count {
            // SAFETY: each independently releasable page is handed off once.
            let page = unsafe { PageCache::from_raw(base + i * PAGE_SIZE, false) };
            cache.put(pn + i as u32, page);
        }
        true
    }

    fn load_missing_page<'a>(
        &self,
        file: &FileNode,
        cache: &'a mut PageMap,
        pn: u32,
        readahead: bool,
    ) -> VfsResult<(&'a mut PageCache, Option<(u32, PageCache)>)> {
        #[cfg(feature = "profile")]
        crate::profile::inc_page_cache_miss();
        if readahead && !self.in_memory && self.try_readahead(file, cache, pn) {
            return Ok((cache.get_mut(pn).unwrap(), None));
        }
        let evicted = self.make_room(file, cache)?;

        // Page not in cache, read it
        let mut page = PageCache::new()?;
        if self.in_memory {
            page.data().fill(0);
        } else {
            let page_start = pn as u64 * PAGE_SIZE as u64;
            let on_disk = self.shared.on_disk_len.load(Ordering::Acquire);
            if on_disk != LEN_UNKNOWN && page_start >= on_disk {
                page.data().fill(0);
            } else {
                let read = file.read_page(page.data(), page_start)?;
                // File-backed mappings must never expose allocator contents beyond EOF.
                page.data()[read..].fill(0);
            }
        }
        cache.put(pn, page);
        Ok((cache.get_mut(pn).unwrap(), evicted))
    }

    fn evict_lru(
        &self,
        file: &FileNode,
        cache: &mut PageMap,
    ) -> VfsResult<Option<(u32, PageCache)>> {
        if let Some(pn) = cache.peek_victim() {
            self.evict_cache(file, pn, cache.get_mut(pn).unwrap())?;
        }
        Ok(cache.pop_victim())
    }

    fn make_room(
        &self,
        file: &FileNode,
        cache: &mut PageMap,
    ) -> VfsResult<Option<(u32, PageCache)>> {
        if cache.is_full() {
            self.evict_lru(file, cache)
        } else {
            Ok(None)
        }
    }

    /// Visits a resident range and identifies its current contents. Shared-mapped
    /// pages take the ordinary file fault path because user stores bypass this lock.
    pub fn with_resident_snapshot(&self, offset: u64, len: usize, visit: impl FnOnce(u64, &[u8])) {
        self.with_resident_range(offset, len, |page, range| {
            if page.mapped {
                return;
            }
            let id = *page.snapshot_id.get_or_insert_with(|| NEXT_SNAPSHOT_ID.fetch_add(1, Ordering::Relaxed));
            visit(id, &page.bytes()[range]);
        });
    }

    /// Visit consecutive complete snapshot pages under a single cache lock.
    /// Nonblocking callers may only reuse existing snapshot identities.
    pub fn visit_resident_snapshots<const NOWAIT: bool>(
        &self, offset: u64, limit: usize, mut visit: impl FnMut(u64, &[u8]) -> bool,
    ) {
        if offset % PAGE_SIZE as u64 != 0 || limit == 0 { return; }
        let Ok(first) = u32::try_from(offset / PAGE_SIZE as u64) else { return };
        let mut pages = if NOWAIT {
            let Some(pages) = self.shared.page_cache.try_lock() else { return };
            pages
        } else {
            self.shared.page_cache.lock()
        };
        let size = match self.shared.cached_len.load(Ordering::Acquire) {
            LEN_UNKNOWN if NOWAIT => return,
            LEN_UNKNOWN => match self.inner.len() { Ok(n) => n, Err(_) => return },
            size => size,
        };
        let count = limit.min((size.saturating_sub(offset) / PAGE_SIZE as u64) as usize);
        for index in 0..count {
            let Some(pn) = first.checked_add(index as u32) else { break };
            let Some(page) = pages.get_mut(pn) else { break };
            if page.mapped || (NOWAIT && page.snapshot_id.is_none()) { break; }
            let id = *page.snapshot_id.get_or_insert_with(|| NEXT_SNAPSHOT_ID.fetch_add(1, Ordering::Relaxed));
            if !visit(id, page.bytes()) { break; }
        }
    }

    /// Visits a resident range in one file page without reading from disk.
    pub fn with_resident_bytes(&self, offset: u64, len: usize, visit: impl FnOnce(&[u8])) {
        self.with_resident_range(offset, len, |page, range| visit(&page.bytes()[range]));
    }

    fn with_resident_range(
        &self, offset: u64, len: usize, visit: impl FnOnce(&mut PageCache, Range<usize>),
    ) {
        let Ok(pn) = u32::try_from(offset / PAGE_SIZE as u64) else {
            return;
        };
        let start = (offset % PAGE_SIZE as u64) as usize;
        let mut pages = self.shared.page_cache.lock();
        let size = {
            let cached = self.shared.cached_len.load(Ordering::Acquire);
            if cached != LEN_UNKNOWN {
                Some(cached)
            } else {
                self.inner.len().ok()
            }
        };
        if let Some(page) = pages.get_mut(pn)
            && len <= PAGE_SIZE - start
            && size.is_some_and(|size| offset <= size && len as u64 <= size - offset)
        {
            visit(page, start..start + len);
        }
    }

    /// Supply resident frames on demand under a single cache guard. The
    /// callback must install mappings synchronously and never reenter the
    /// file cache. Only pages actually consumed by the leaf walk are marked
    /// mapped, even if a hole or an occupied PTE cuts the run short.
    pub fn with_resident_frames<R>(
        &self,
        first: u32,
        map: impl FnOnce(&mut ResidentFrames<'_>) -> R,
    ) -> R {
        if self.in_memory {
            self.materialize_memory();
        }
        let mut guard = self.shared.page_cache.lock();
        let idx = first as usize;
        let guard_ref = &mut *guard;
        let direct = guard_ref.direct.as_mut_slice();
        // The guard fixes the direct slice for this walk. Compute the page
        // after it once, instead of updating two indices on every PTE.
        // A short slice still ends in a hole before the overflow tree.
        let overflow_pn = first.max(direct.len() as u32);
        let direct_rem = if idx < direct.len() { &mut direct[idx..] } else { &mut [] };
        let mut frames = ResidentFrames {
            direct: direct_rem.iter_mut(),
            overflow: &mut guard_ref.overflow,
            overflow_pn,
        };
        map(&mut frames)
    }

    /// Visit one complete disk-backed page without blocking or performing I/O.
    /// The page-map guard spans the entire callback, including PTE installation.
    #[inline]
    pub fn try_with_resident_page<R>(
        &self, pn: u32, visit: impl FnOnce(&mut PageCache) -> R,
    ) -> Option<R> {
        if self.in_memory { return None; }
        let mut guard = self.shared.page_cache.try_lock()?;
        self.inner.entry().as_file().ok()?;
        let length = self.shared.cached_len.load(Ordering::Acquire);
        if length == LEN_UNKNOWN || (u64::from(pn) + 1) * PAGE_SIZE as u64 > length {
            return None;
        }
        let page = guard.get_mut(pn)?;
        #[cfg(feature = "profile")]
        crate::profile::inc_page_cache_hit();
        Some(visit(page))
    }

    /// Invokes `f` with the cached page at `pn`, or `None` if it is not cached.
    pub fn with_page<R>(&self, pn: u32, f: impl FnOnce(Option<&mut PageCache>) -> R) -> R {
        if self.in_memory { self.materialize_memory(); }
        let mut guard = self.shared.page_cache.lock();
        let page = guard.get_mut(pn);
        #[cfg(feature = "profile")]
        if page.is_some() {
            crate::profile::inc_page_cache_hit();
        } else {
            crate::profile::inc_page_cache_miss();
        }
        f(page)
    }

    /// Invokes `f` with the cached page at `pn`, loading it from disk if absent.
    ///
    /// If loading the page causes an eviction, the evicted `(page_number, page)`
    /// pair is also passed to `f`.
    pub fn with_page_or_insert<R>(
        &self,
        pn: u32,
        f: impl FnOnce(&mut PageCache, Option<(u32, PageCache)>) -> VfsResult<R>,
    ) -> VfsResult<R> {
        if self.in_memory { self.materialize_memory(); }
        let mut guard = self.shared.page_cache.lock();
        self.visit_page(self.inner.entry().as_file()?, &mut guard, pn, false, f)
    }

    /// Reads data from the file at `offset` into `dst`.
    pub fn read_at(&self, mut dst: impl Write + IoBufMut, offset: u64) -> VfsResult<usize> {
        if self.in_memory { self.materialize_memory(); }
        let file = self.inner.entry().as_file()?;
        let len = {
            let cached = self.shared.cached_len.load(Ordering::Acquire);
            if cached != LEN_UNKNOWN {
                cached
            } else {
                self.ensure_lengths(file)?.0
            }
        };
        let end = offset.saturating_add(dst.remaining_mut() as u64).min(len);
        if end <= offset { return Ok(0); }
        #[cfg(feature = "ext4")]
        if offset == 0
            && !self.in_memory
            && self.shared.mapping_prepared.load(Ordering::Acquire) == 0
        {
            self.prepare_shared_mapping(FileFlags::READ);
        }
        const BATCH_PAGES: usize = 128;
        let mut pos = offset;
        while pos < end {
            let mut guard = self.shared.page_cache.lock();
            let pn = u32::try_from(pos / PAGE_SIZE as u64).map_err(|_| VfsError::InvalidInput)?;
            let within = pos as usize % PAGE_SIZE;
            let remaining = (end - pos) as usize;
            if within == 0 && remaining >= 2 * PAGE_SIZE {
                let max_pages = (remaining / PAGE_SIZE).min(BATCH_PAGES);
                let hit_result = {
                    let mut chunks: [&[u8]; BATCH_PAGES] = [&[]; BATCH_PAGES];
                    let mut n = 0;
                    let idx = pn as usize;
                    if idx < guard.direct.len() {
                        for slot in guard.direct.iter().skip(idx).take(max_pages) {
                            let Some(page) = slot else { break };
                            chunks[n] = page.bytes();
                            n += 1;
                        }
                    } else {
                        let mut expect = pn;
                        for (&page_pn, page) in guard.overflow.range(pn..) {
                            if page_pn != expect || n >= max_pages {
                                break;
                            }
                            chunks[n] = page.bytes();
                            n += 1;
                            expect += 1;
                        }
                    }
                    if n >= 2 {
                        dst.write_page_batch(&chunks[..n]).map(|res| (n, res))
                    } else {
                        None
                    }
                };
                if let Some((n, result)) = hit_result {
                    let copied = match result {
                        Err(_) if pos != offset => break,
                        other => other?,
                    };
                    pos += copied as u64;
                    if copied < n * PAGE_SIZE { break; }
                    continue;
                }
                if !self.in_memory && guard.get_mut(pn).is_none() {
                    let headroom = guard.cap.map_or(max_pages, |c| c.saturating_sub(guard.len()));
                    let mut want = 0;
                    while want < max_pages.min(headroom)
                        && guard.get_mut(pn + want as u32).is_none()
                    {
                        want += 1;
                    }
                    if want >= 2
                        && let Ok(base) = PageCache::alloc_contiguous(want)
                    {
                        let page_start = pn as u64 * PAGE_SIZE as u64;
                        let total_bytes = want * PAGE_SIZE;
                        let on_disk = self.shared.on_disk_len.load(Ordering::Acquire);
                        let raw = unsafe {
                            core::slice::from_raw_parts_mut(base as *mut u8, total_bytes)
                        };
                        let read_res = if on_disk != LEN_UNKNOWN && page_start >= on_disk {
                            raw.fill(0);
                            Ok(0)
                        } else {
                            file.read_at(raw, page_start)
                        };
                        match read_res {
                            Ok(read_len) => {
                                if read_len < total_bytes {
                                    raw[read_len..].fill(0);
                                }
                                for i in 0..want {
                                    let p = unsafe { PageCache::from_raw(base + i * PAGE_SIZE, false) };
                                    guard.put(pn + i as u32, p);
                                }
                                let slice = unsafe {
                                    core::slice::from_raw_parts(base as *const u8, total_bytes)
                                };
                                let copied = if let Some(result) = dst.write_page_batch(&[slice]) {
                                    match result {
                                        Err(_) if pos != offset => break,
                                        other => other?,
                                    }
                                } else {
                                    match dst.write(slice) {
                                        Err(_) if pos != offset => break,
                                        other => other?,
                                    }
                                };
                                pos += copied as u64;
                                if copied < total_bytes { break; }
                                continue;
                            }
                            Err(err) => {
                                global_allocator().dealloc_pages(base, want, UsageKind::PageCache);
                                if pos != offset {
                                    break;
                                }
                                return Err(err);
                            }
                        }
                    }
                }
            }
            let count = remaining.min(PAGE_SIZE - within);
            let copied = match self.visit_page(file, &mut guard, pn, true, |page, _| {
                dst.write(&page.bytes()[within..within + count])
            }) {
                Err(_) if pos != offset => break,
                result => result?,
            };
            pos += copied as u64;
            if copied < count { break; }
        }
        Ok((pos - offset) as usize)
    }

    // A contiguous write copied the whole run but could not reserve it.
    // Match single-page writes without re-reading the input. Keep completed
    // overwrites and only the prefix whose growth we can actually reserve.
    #[cold]
    #[inline(never)]
    fn commit_write_prefix(
        &self, file: &FileNode, cache: &mut PageMap, old: u64,
        pos: u64, pages: usize, error: VfsError,
    ) -> usize {
        let mut len = old;
        if error == VfsError::StorageFull {
            for i in 1..pages {
                let end = pos + (i * PAGE_SIZE) as u64;
                if end <= len { continue; }
                if file.ensure_len(end).is_err() { break; }
                len = end;
            }
            if len > old {
                self.shared.cached_len.store(len, Ordering::Release);
                #[cfg(feature = "ext4")]
                if !self.shared.indexed {
                    self.shared.on_disk_len.store(len, Ordering::Release);
                }
                #[cfg(not(feature = "ext4"))]
                self.shared.on_disk_len.store(len, Ordering::Release);
            }
        }
        for i in 0..pages {
            let start = pos + (i * PAGE_SIZE) as u64;
            let pn = (start / PAGE_SIZE as u64) as u32;
            if start >= len {
                cache.pop(pn);
            } else if start + PAGE_SIZE as u64 > len
                && let Some(page) = cache.get_mut(pn)
            {
                page.data()[(len - start) as usize..].fill(0);
            }
        }
        (pages * PAGE_SIZE).min(len.saturating_sub(pos) as usize)
    }

    // The page map is shared by all cached opens of this inode. Select EOF
    // while holding its lock, in the same critical section as the writes.
    fn write_cached(&self, mut buf: impl Read + IoBuf, position: Option<u64>) -> VfsResult<(usize, u64)> {
        if self.in_memory { self.materialize_memory(); }
        let remaining = buf.remaining() as u64;
        if remaining == 0 && let Some(offset) = position {
            return Ok((0, offset));
        }
        let file = self.inner.entry().as_file()?;
        let mut cache = self.shared.page_cache.lock();
        let (mut cached_len, _) = self.ensure_lengths(file)?;
        let offset = position.unwrap_or(cached_len);
        offset.checked_add(remaining).ok_or(VfsError::InvalidInput)?;
        let mut written = 0;
        while buf.remaining() != 0 {
            let pos = offset + written as u64;
            let pn = (pos / PAGE_SIZE as u64) as u32;
            let start = (pos % PAGE_SIZE as u64) as usize;
            let count = buf.remaining().min(PAGE_SIZE - start);
            let page_start = pn as u64 * PAGE_SIZE as u64;
            let mut overwrite = |page: &mut PageCache| -> VfsResult<usize> {
                let n = buf.read(&mut page.data()[start..start + count])?;
                if n != 0 {
                    page.dirty |= !self.in_memory;
                }
                Ok(n)
            };
            cache.repeat_proof = None;
            // A resident page needs neither the backing length nor another
            // page-map probe. In particular this is the common sub-page write.
            let n = if let Some(page) = cache.get_mut(pn) {
                #[cfg(feature = "profile")]
                crate::profile::inc_page_cache_hit();
                overwrite(page)?
            } else if count == PAGE_SIZE {
                let max_pages = (buf.remaining() / PAGE_SIZE).min(128);
                let headroom = cache.cap.map_or(max_pages, |c| c.saturating_sub(cache.len()));
                let mut contiguous = 0;
                while contiguous < max_pages.min(headroom)
                    && cache.get_mut(pn + contiguous as u32).is_none()
                {
                    contiguous += 1;
                }
                if contiguous >= 2
                    && let Ok(base) = PageCache::alloc_contiguous(contiguous)
                {
                    let total_bytes = contiguous * PAGE_SIZE;
                    let raw = unsafe {
                        core::slice::from_raw_parts_mut(base as *mut u8, total_bytes)
                    };
                    if let Err(err) = buf.read_exact(raw) {
                        global_allocator().dealloc_pages(base, contiguous, UsageKind::PageCache);
                        return Err(err.into());
                    }
                    let dirty = !self.in_memory;
                    for i in 0..contiguous {
                        let page = unsafe { PageCache::from_raw(base + i * PAGE_SIZE, dirty) };
                        cache.put(pn + i as u32, page);
                    }
                    #[cfg(feature = "profile")]
                    for _ in 0..contiguous {
                        crate::profile::inc_page_cache_miss();
                    }
                    written += total_bytes;
                    let new_len = offset + written as u64;
                    if new_len > cached_len {
                        if let Err(err) = file.ensure_len(new_len) {
                            let committed = self.commit_write_prefix(
                                file, &mut cache, cached_len, pos, contiguous, err,
                            );
                            let done = written - total_bytes + committed;
                            return if done == 0 {
                                Err(err)
                            } else {
                                Ok((done, offset + done as u64))
                            };
                        }
                        self.shared.cached_len.store(new_len, Ordering::Release);
                        cached_len = new_len;
                        #[cfg(feature = "ext4")]
                        if !self.shared.indexed {
                            self.shared.on_disk_len.store(new_len, Ordering::Release);
                        }
                        #[cfg(not(feature = "ext4"))]
                        self.shared.on_disk_len.store(new_len, Ordering::Release);
                    }
                    continue;
                }
                #[cfg(feature = "profile")]
                crate::profile::inc_page_cache_miss();
                // The old bytes are all replaced. Publish only after the input
                // copy and any necessary eviction have both succeeded.
                self.make_room(file, &mut cache)?;
                let mut page = PageCache::new()?;
                buf.read_exact(page.data())?;
                page.dirty = !self.in_memory;
                cache.put(pn, page);
                count
            } else if self.in_memory || page_start >= self.shared.on_disk_len.load(Ordering::Acquire) {
                #[cfg(feature = "profile")]
                crate::profile::inc_page_cache_miss();
                // Brand-new page past the on-disk EOF: avoid reading zeros from disk.
                self.make_room(file, &mut cache)?;
                let mut page = PageCache::new()?;
                let data = page.data();
                if start > 0 {
                    data[..start].fill(0);
                }
                if start + count < PAGE_SIZE {
                    data[start + count..].fill(0);
                }
                let n = buf.read(&mut data[start..start + count])?;
                if n == 0 {
                    break;
                }
                if n < count {
                    data[start + n..start + count].fill(0);
                }
                page.dirty = !self.in_memory;
                cache.put(pn, page);
                n
            } else {
                let page = self.load_missing_page(file, &mut cache, pn, false)?.0;
                overwrite(page)?
            };
            if n == 0 {
                break;
            }
            written += n;
            let new_end = offset + written as u64;
            if new_end > cached_len {
                // Reserve before exposing a longer file. A failed extension
                // can still have overwritten bytes below the original EOF.
                if let Err(err) = file.ensure_len(new_end) {
                    if page_start >= cached_len {
                        cache.pop(pn);
                    } else if let Some(page) = cache.get_mut(pn) {
                        page.data()[(cached_len - page_start) as usize..].fill(0);
                    }
                    let done = written - n + n.min(cached_len.saturating_sub(pos) as usize);
                    return if done == 0 { Err(err) } else { Ok((done, offset + done as u64)) };
                }
                self.shared.cached_len.store(new_end, Ordering::Release);
                cached_len = new_end;
                // Indexed files can donate these pages on close. Keep
                // their data watermark at the last submitted byte.
                #[cfg(feature = "ext4")]
                if self.shared.indexed {
                    continue;
                }
                self.shared.on_disk_len.store(new_end, Ordering::Release);
            }
        }
        Ok((written, offset + written as u64))
    }

    /// Writes `buf` to the file at `offset`.
    pub fn write_at(&self, buf: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.write_cached(buf, Some(offset)).map(|(n, _)| n)
    }

    /// Appends `buf` to the end of the file. Returns `(bytes_written, new_end)`.
    pub fn append(&self, buf: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.write_cached(buf, None)
    }

    /// Truncates or extends the file to `len` bytes.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        let file = self.inner.entry().as_file()?;
        if len == 0 && let Some(memory) = &self.shared.memory
            && let Some(data) = memory.lock().as_mut()
        {
            file.set_len(0)?;
            self.shared.cached_len.store(0, Ordering::Release);
            self.shared.on_disk_len.store(0, Ordering::Release);
            *data = DirectMemFile::default();
            return Ok(());
        }
        if self.in_memory { self.materialize_memory(); }
        let mut guard = self.shared.page_cache.lock();
        guard.repeat_proof = None;
        let (old_len, _) = self.ensure_lengths(file)?;
        file.set_len(len)?;
        self.shared.cached_len.store(len, Ordering::Release);
        self.shared.on_disk_len.store(len, Ordering::Release);

        let old_last_page = (old_len / PAGE_SIZE as u64) as u32;
        let new_last_page = (len / PAGE_SIZE as u64) as u32;
        if old_len < len {
            if let Some(page) = guard.get_mut(old_last_page) {
                let page_start = old_last_page as u64 * PAGE_SIZE as u64;
                let old_page_offset = (old_len - page_start) as usize;
                let new_page_offset = (len - page_start).min(PAGE_SIZE as u64) as usize;
                page.data()[old_page_offset..new_page_offset].fill(0);
            }
        } else if len == 0 {
            while let Some((pn, mut page)) = guard.pop_victim() {
                // Memory-backed pages may also have shared user mappings.
                page.dirty = false;
                self.evict_cache(file, pn, &mut page)?;
            }
        } else {
            if let Some(page) = guard.get_mut(new_last_page) {
                let page_start = new_last_page as u64 * PAGE_SIZE as u64;
                let new_page_offset = (len - page_start) as usize;
                if new_page_offset < PAGE_SIZE {
                    page.data()[new_page_offset..].fill(0);
                }
            }
            if old_last_page > new_last_page {
                let keys = guard.keys_gt(new_last_page);
                for pn in keys {
                    if let Some(mut page) = guard.pop(pn) {
                        // Don't write back pages since they're discarded
                        page.dirty = false;
                        self.evict_cache(file, pn, &mut page)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Flushes all cached pages back to disk.
    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.sync_inner(data_only, false)
    }

    fn sync_inner(&self, data_only: bool, _closing: bool) -> VfsResult<()> {
        if self.in_memory {
            return Ok(());
        }
        let file = self.inner.entry().as_file()?;
        let mut guard = self.shared.page_cache.lock();
        // With a shared mapping the eviction callback revokes writable PTEs,
        // so the next store will fault and mark its page dirty again.
        if !self.shared.evict_listeners.lock().is_empty() {
            while self.evict_lru(file, &mut guard)?.is_some() {}
            let cached_len = self.shared.cached_len.load(Ordering::Acquire);
            let on_disk_len = self.shared.on_disk_len.load(Ordering::Acquire);
            if cached_len != LEN_UNKNOWN && (on_disk_len == LEN_UNKNOWN || cached_len > on_disk_len) {
                file.ensure_len(cached_len)?;
                self.shared.on_disk_len.store(cached_len, Ordering::Release);
            }
            return file.sync(data_only);
        }
        let dirty = guard.dirty_pages();
        let cached_len = self.shared.cached_len.load(Ordering::Acquire);
        let on_disk_len = self.shared.on_disk_len.load(Ordering::Acquire);
        let needs_extend = cached_len != LEN_UNKNOWN
            && (on_disk_len == LEN_UNKNOWN || cached_len > on_disk_len);
        if dirty.is_empty() && !needs_extend {
            #[cfg(feature = "ext4")]
            if _closing && !guard.is_empty()
                && let MappingReuse::ReadOnly(slot) = &*self.shared.mapping_reuse.lock()
                && let Some(slot) = slot.upgrade()
            {
                let cap = guard.cap;
                let empty = match cap {
                    Some(c) => PageMap::new(c),
                    None => PageMap::new_unbounded(),
                };
                let saved = core::mem::replace(&mut *guard, empty);
                *slot.lock() = Some(saved);
                return Ok(());
            }
            if _closing {
                guard.clear();
            }
            #[cfg(feature = "ext4")]
            if _closing && self.inner.entry().downcast::<crate::fs::ext4::Inode>().is_ok() {
                return Ok(());
            }
            return file.sync(data_only);
        }
        let len = if cached_len != LEN_UNKNOWN {
            cached_len
        } else {
            file.len()?
        };
        if needs_extend {
            file.ensure_len(len)?;
        }
        const MAX_BATCH: usize = 128;
        let mut buffer = Vec::new();
        let mut max_written_end = if needs_extend {
            len
        } else if on_disk_len == LEN_UNKNOWN {
            0
        } else {
            on_disk_len
        };
        let mut pending = dirty.as_slice();
        while let Some((&first, _)) = pending.split_first() {
            let mut count = 1;
            while count < pending.len() && count < MAX_BATCH && pending[count] - first == count as u32 {
                count += 1;
            }
            let offset = u64::from(first) * PAGE_SIZE as u64;
            let bytes = len.saturating_sub(offset).min((count * PAGE_SIZE) as u64) as usize;
            if bytes != 0 {
                #[cfg(feature = "ext4")]
                let is_closing_ext4 = _closing
                    && self.inner.entry().downcast::<crate::fs::ext4::Inode>().is_ok();
                #[cfg(not(feature = "ext4"))]
                let is_closing_ext4 = false;

                let written = if count == 1 {
                    let source = guard.get_mut(first).unwrap().data();
                    #[cfg(feature = "ext4")]
                    if is_closing_ext4 {
                        self.inner
                            .entry()
                            .downcast::<crate::fs::ext4::Inode>()
                            .unwrap()
                            .write_on_close(&source[..bytes], offset)?
                    } else {
                        file.write_at(&source[..bytes], offset)?
                    }
                    #[cfg(not(feature = "ext4"))]
                    file.write_at(&source[..bytes], offset)?
                } else if !is_closing_ext4 {
                    let mut slices: [&[u8]; MAX_BATCH] = [&[]; MAX_BATCH];
                    let map = &*guard;
                    for (idx, &pn) in pending[..count].iter().enumerate() {
                        let page = if (pn as usize) < map.direct.len() {
                            map.direct[pn as usize].as_ref().unwrap()
                        } else {
                            map.overflow.get(&pn).unwrap()
                        };
                        slices[idx] = page.bytes();
                    }
                    file.write_pages_at(&slices[..count], bytes, offset)?
                } else {
                    if buffer.capacity() < count * PAGE_SIZE {
                        let _ = buffer.try_reserve_exact(count * PAGE_SIZE - buffer.capacity());
                    }
                    buffer.clear();
                    for &pn in &pending[..count] {
                        buffer.extend_from_slice(guard.get_mut(pn).unwrap().data());
                    }
                    #[cfg(feature = "ext4")]
                    {
                        self.inner
                            .entry()
                            .downcast::<crate::fs::ext4::Inode>()
                            .unwrap()
                            .write_on_close(&buffer[..bytes], offset)?
                    }
                    #[cfg(not(feature = "ext4"))]
                    unreachable!()
                };
                if written != bytes {
                    return Err(VfsError::Io);
                }
                max_written_end = max_written_end.max(offset + bytes as u64);
            }
            pending = &pending[count..];
        }
        if len > max_written_end {
            file.ensure_len(len)?;
            max_written_end = len;
        }
        if !_closing {
            file.sync(data_only)?;
        }
        for pn in dirty {
            guard.get_mut(pn).unwrap().dirty = false;
        }
        self.shared.on_disk_len.store(max_written_end.max(len), Ordering::Release);
        if _closing {
            guard.clear();
        }
        Ok(())
    }

    /// Returns a reference to the underlying [`Location`].
    pub fn location(&self) -> &Location {
        &self.inner
    }
}

impl Drop for CachedFile {
    fn drop(&mut self) {
        #[cfg(all(feature = "ext4", feature = "times"))]
        if self.transferred {
            return;
        }
        if Arc::strong_count(&self.shared) > 1 {
            // An indexed stat can temporarily own a reference under the
            // non-preemptible registry lock. Only another CPU can overlap.
            #[cfg(feature = "ext4")]
            if !self.shared.indexed || axhal::cpu_num() == 1
                || self.inner.entry().downcast::<crate::fs::ext4::Inode>()
                    .is_ok_and(|inode| inode.has_other_cache_owner(&self.shared))
            {
                return;
            }
            #[cfg(not(feature = "ext4"))]
            return;
        }
        #[cfg(feature = "ext4")]
        if !self.in_memory
            && self.shared.can_retain()
            && let Ok(inode) = self.inner.entry().downcast::<crate::fs::ext4::Inode>()
        {
            inode.retain_shared(self.shared.clone());
            return;
        }
        if let Err(err) = self.sync_inner(false, true) {
            warn!("Failed to sync file on drop: {err:?}");
        }
    }
}

/// Low-level interface for file operations.
#[derive(Clone)]
pub enum FileBackend {
    /// File I/O goes through the page cache.
    Cached(CachedFile),
    /// File I/O bypasses the page cache and hits the VFS directly.
    Direct(Location),
}

impl FileBackend {
    pub(crate) fn new_direct(location: Location) -> Self {
        Self::Direct(location)
    }

    pub(crate) fn new_cached(location: Location) -> Self {
        Self::Cached(CachedFile::get_or_create(location))
    }

    /// Reads data from the file at `offset` into `dst`.
    pub fn read_at(&self, mut dst: impl Write + IoBufMut, mut offset: u64) -> VfsResult<usize> {
        match self {
            Self::Cached(cached) => cached.read_at(dst, offset),
            Self::Direct(loc) => dst.read_from(&mut axio::read_fn(|buf| {
                loc.entry().as_file()?.read_at(buf, offset).inspect(|read| {
                    offset += *read as u64;
                })
            })),
        }
    }

    /// Writes `src` to the file at `offset`.
    pub fn write_at(&self, mut src: impl Read + IoBuf, mut offset: u64) -> VfsResult<usize> {
        match self {
            Self::Cached(cached) => cached.write_at(src, offset),
            Self::Direct(loc) => src.write_to(&mut axio::write_fn(|buf| {
                loc.entry()
                    .as_file()?
                    .write_at(buf, offset)
                    .inspect(|written| {
                        offset += *written as u64;
                    })
            })),
        }
    }

    /// Appends `src` to the end of the file. Returns `(bytes_written, new_end)`.
    pub fn append(&self, mut src: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        match self {
            Self::Cached(cached) => cached.append(src),
            Self::Direct(loc) => {
                let mut end = 0;
                src.write_to(&mut axio::write_fn(|buf| {
                    loc.entry().as_file()?.append(buf).map(|(n, offset)| {
                        end = offset;
                        n
                    })
                }))
                .map(|n| (n, end))
            }
        }
    }

    /// Returns a reference to the underlying [`Location`].
    pub fn location(&self) -> &Location {
        match self {
            Self::Cached(cached) => cached.location(),
            Self::Direct(loc) => loc,
        }
    }

    /// Flushes cached data (and optionally metadata) to disk.
    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        match self {
            Self::Cached(cached) => cached.sync(data_only),
            Self::Direct(loc) => loc.entry().as_file()?.sync(data_only),
        }
    }

    /// Truncates or extends the file to `len` bytes.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        match self {
            Self::Cached(cached) => cached.set_len(len),
            Self::Direct(loc) => loc.entry().as_file()?.set_len(len),
        }
    }
}

enum OpenBackend {
    Ready(FileBackend),
    Lazy(Location, spin::Once<FileBackend>),
}

impl OpenBackend {
    fn location(&self) -> &Location {
        match self {
            Self::Ready(backend) => backend.location(),
            Self::Lazy(loc, _) => loc,
        }
    }

    fn active(&self) -> &FileBackend {
        match self {
            Self::Ready(backend) => backend,
            Self::Lazy(loc, slot) => slot.get().unwrap_or_else(|| {
                // Reopen and mmap may already have published the inode's cache.
                // Perform the potentially blocking lookup before entering Once.
                let backend = FileBackend::new_cached(loc.clone());
                slot.call_once(move || backend)
            }),
        }
    }
}

/// Provides `std::fs::File`-like interface.
pub struct File {
    inner: OpenBackend,
    flags: FileFlags,
    sync_writes: bool,
    position: Option<Mutex<u64>>,
    #[cfg(feature = "times")]
    access_flags: AtomicU8,
}

impl File {
    /// Creates a new [`File`] from a [`FileBackend`] and access flags.
    pub fn new(inner: FileBackend, flags: FileFlags) -> Self {
        Self::from_backend(OpenBackend::Ready(inner), flags)
    }

    fn from_backend(inner: OpenBackend, flags: FileFlags) -> Self {
        let position = if inner.location().flags().contains(NodeFlags::STREAM) {
            None
        } else {
            Some(Mutex::new(if flags.contains(FileFlags::APPEND) {
                inner.location().len().unwrap_or_default()
            } else {
                0
            }))
        };
        Self {
            inner,
            flags,
            sync_writes: false,
            position,
            #[cfg(feature = "times")]
            access_flags: AtomicU8::new(0),
        }
    }

    /// Opens an existing file for reading.
    pub fn open(context: &FsContext, path: impl AsRef<Path>) -> VfsResult<Self> {
        OpenOptions::new()
            .read(true)
            .open(context, path.as_ref())
            .and_then(OpenResult::into_file)
    }

    /// Opens a file for writing, creating it if it does not exist and
    /// truncating it if it does.
    pub fn create(context: &FsContext, path: impl AsRef<Path>) -> VfsResult<Self> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(context, path.as_ref())
            .and_then(OpenResult::into_file)
    }

    /// Checks that the file has the required `flags` and returns the backend.
    pub fn access(&self, flags: FileFlags) -> VfsResult<&FileBackend> {
        if self.flags.contains(flags) && !self.is_path() {
            Ok(self.inner.active())
        } else {
            Err(VfsError::BadFileDescriptor)
        }
    }

    /// Returns `true` if this is a path-only handle (no I/O permitted).
    pub fn is_path(&self) -> bool {
        self.flags.contains(FileFlags::PATH)
    }

    /// Returns the access flags this file was opened with.
    pub fn flags(&self) -> FileFlags {
        self.flags
    }

    /// Returns a reference to the underlying [`FileBackend`].
    pub fn backend(&self) -> VfsResult<&FileBackend> {
        self.access(FileFlags::empty())
    }

    /// Returns a reference to the underlying [`Location`].
    pub fn location(&self) -> &Location {
        self.inner.location()
    }

    #[cfg(feature = "times")]
    fn mark_access(&self, bits: u8) {
        // Bits are accumulated for the lifetime of this open file description.
        if self.access_flags.load(Ordering::Relaxed) & bits != bits {
            self.access_flags.fetch_or(bits, Ordering::Relaxed);
        }
    }

    /// Reads a number of bytes starting from a given offset.
    pub fn read_at(&self, dst: impl Write + IoBufMut, offset: u64) -> VfsResult<usize> {
        self.access(FileFlags::READ)?.read_at(dst, offset)
    }

    /// Writes a number of bytes starting from a given offset.
    pub fn write_at(&self, src: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        #[cfg(feature = "ext4")]
        if offset == 0
            && let OpenBackend::Lazy(loc, slot) = &self.inner
            && slot.get().is_none()
            && self.flags.contains(FileFlags::WRITE)
            && !self.flags.intersects(FileFlags::APPEND | FileFlags::PATH)
            && !self.sync_writes
            && let size @ 1..=INITIAL_LIMIT = src.remaining()
            && let Ok(inode) = loc.entry().downcast::<crate::fs::ext4::Inode>()
            && inode.can_stage_initial()
        {
            // Copy outside all ext4 locks. A user fault can itself need ext4.
            let data = copy_initial(src, size)?;
            let n = data.len();
            if n == 0 {
                return Ok(0);
            }
            // A short input may have reserved more storage than its byte
            // charge. Replay it instead of retaining an oversized buffer.
            let staged = if n == size { inode.stage_initial(data) } else { Err(data) };
            if let Err(data) = staged {
                let replay = Replay { data: &data, offset: 0 };
                return self.finish_write(self.inner.active().write_at(replay, 0)?);
            }
            return Ok(n);
        }
        let written = self.access(FileFlags::WRITE)?.write_at(src, offset)?;
        self.finish_write(written)
    }

    /// Request durable completion of successful writes on this open description.
    pub fn set_sync_writes(&mut self, enable: bool) {
        self.sync_writes = enable;
    }

    fn finish_write(&self, written: usize) -> VfsResult<usize> {
        if written != 0 {
            // Only ordinary writes need a deferred timestamp. In particular,
            // activating the cache after a staged write must not dirty it again.
            #[cfg(feature = "times")]
            self.mark_access(3);
            if self.sync_writes {
                self.sync(false)?;
            }
        }
        Ok(written)
    }

    /// Attempts to sync OS-internal file content and metadata to disk.
    ///
    /// If `data_only` is `true`, only the file data is synced, not the
    /// metadata.
    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        let backend = self.backend()?;
        backend.sync(data_only)?;
        // An indexed inode shares one page cache across all opens and
        // aliases. Its dirty pages, length and inode have just been synced.
        #[cfg(feature = "ext4")]
        if let FileBackend::Cached(file) = backend
            && file.shared.indexed
            && let Ok(inode) = file.location().entry().downcast::<crate::fs::ext4::Inode>()
        {
            return inode.finish_sync();
        }
        backend.location().filesystem().flush()
    }

    /// A cached fstat with the same node type and mount overrides as
    /// Location::metadata. Never materialize a lazy file here.
    pub fn try_metadata(&self) -> Option<axfs_ng_vfs::Metadata> {
        let loc = self.location();
        let mut metadata = loc.entry().as_file().ok()?.try_metadata()?;
        metadata.node_type = loc.node_type();
        metadata.device = loc.mountpoint().device();
        Some(metadata)
    }

    fn ready_memory(&self, need: FileFlags) -> Option<&CachedFile> {
        if self.is_path() || !self.flags.contains(need) { return None; }
        let backend = match &self.inner {
            OpenBackend::Ready(f) => f,
            OpenBackend::Lazy(_, once) => once.get()?,
        };
        match backend {
            FileBackend::Cached(file) if file.shared.memory.is_some() => Some(file),
            _ => None,
        }
    }

    #[inline(always)]
    fn ready_cached(&self, need: FileFlags) -> Option<&CachedFile> {
        if self.is_path() || !self.flags.contains(need) { return None; }
        let backend = match &self.inner {
            OpenBackend::Ready(f) => f,
            OpenBackend::Lazy(_, once) => once.get()?,
        };
        match backend {
            FileBackend::Cached(file) if !file.in_memory && file.shared.memory.is_none() => Some(file),
            _ => None,
        }
    }

    /// Borrow the resolved backend, without retaining any mutable state.
    #[inline(always)]
    pub fn resident(&self) -> Option<ResidentFile<'_>> {
        Some(ResidentFile { file: self, cache: self.ready_cached(FileFlags::empty())? })
    }

    #[inline]
    pub fn try_cached_seek(&self, pos: SeekFrom) -> Option<u64> {
        self.resident()?.try_cached_seek(pos)
    }

    /// As for [ResidentFile::try_resident_write].
    #[cfg(feature = "ext4")]
    #[inline]
    pub fn try_resident_write(
        &self, len: usize, at: Option<u64>, fill: impl FnOnce(&mut [u8]) -> bool,
    ) -> Option<usize> {
        self.resident()?.try_resident_write(len, at, fill)
    }
}

/// Locked position + `DirectMemFile` guard for consecutive UP IRQ-off calls.
/// Flushes inode length metadata once on drop.
pub struct DirectMemBurst<'a> {
    file: &'a File,
    cache: &'a CachedFile,
    pos: axsync::MutexGuard<'a, u64>,
    state: axsync::MutexGuard<'a, Option<DirectMemFile>>,
    can_read: bool,
    can_write: bool,
    append: bool,
    dirty_len: Option<usize>,
    #[allow(dead_code)]
    dirty_access: u8,
}

impl DirectMemBurst<'_> {
    /// Returns a contiguous single-run slice covering `[pos, pos + count)`
    /// plus the resulting `end` offset, bypassing `DirectMemFile::copy` and
    /// closure indirection on the common resident fast path.
    #[inline(always)]
    pub fn single_run(&mut self, write: bool, len: usize) -> Option<(&mut [u8], usize)> {
        if len == 0 || len > 4 * PAGE_SIZE {
            return None;
        }
        if write {
            if !self.can_write {
                return None;
            }
        } else if !self.can_read {
            return None;
        }
        let data = self.state.as_mut()?;
        let offset = if write && self.append {
            data.len
        } else {
            usize::try_from(*self.pos).ok()?
        };
        if write && offset != data.len {
            return None;
        }
        let count = if write {
            len
        } else {
            len.min(data.len.saturating_sub(offset))
        };
        if count == 0 { return None; }
        let end = offset.checked_add(count)?;
        let (index, within, size) = memory_run_at(offset);
        let run = data.runs.get(index)?;
        if count > size - within { return None; }
        // SAFETY: pinned by the inode mutex; single contiguous run.
        let bytes = unsafe {
            core::slice::from_raw_parts_mut((run.base + within) as *mut u8, count)
        };
        Some((bytes, end))
    }

    #[inline(always)]
    pub fn commit_single_run(&mut self, write: bool, end: usize) {
        if write {
            if let Some(data) = self.state.as_mut() {
                data.len = end;
            }
            self.dirty_len = Some(end);
        }
        *self.pos = end as u64;
        #[cfg(feature = "times")]
        {
            self.dirty_access = self.dirty_access.max(if write { 3 } else { 1 });
        }
    }

    #[inline]
    pub fn io(
        &mut self,
        write: bool,
        len: usize,
        copy: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Option<usize> {
        if len == 0 || len > 4 * PAGE_SIZE {
            return None;
        }
        if write {
            if !self.can_write {
                return None;
            }
        } else if !self.can_read {
            return None;
        }
        let data = self.state.as_mut()?;
        let offset = if write && self.append {
            data.len
        } else {
            usize::try_from(*self.pos).ok()?
        };
        if write && offset != data.len {
            return None;
        }
        let count = if write {
            len
        } else {
            len.min(data.len.saturating_sub(offset))
        };
        if count == 0 {
            return Some(0);
        }
        let end = offset.checked_add(count)?;
        if end.div_ceil(PAGE_SIZE) > u32::MAX as usize {
            return None;
        }
        if write {
            let (last, _, _) = memory_run_at(end - 1);
            if last >= data.runs.len() {
                return None;
            }
        }
        if !data.copy(offset, count, write, copy) {
            return None;
        }
        if write {
            data.len = end;
            self.dirty_len = Some(end);
        }
        *self.pos = end as u64;
        #[cfg(feature = "times")]
        {
            self.dirty_access = self.dirty_access.max(if write { 3 } else { 1 });
        }
        Some(count)
    }
}

impl Drop for DirectMemBurst<'_> {
    fn drop(&mut self) {
        if let Some(end) = self.dirty_len {
            if let Ok(node) = self.cache.inner.entry().as_file() {
                let _ = node.try_set_memory_len(end as u64);
            }
            let order = if axhal::cpu_num() == 1 {
                Ordering::Relaxed
            } else {
                Ordering::Release
            };
            self.cache.shared.cached_len.store(end as u64, order);
            self.cache.shared.on_disk_len.store(end as u64, order);
        }
        #[cfg(feature = "times")]
        if self.dirty_access != 0 {
            self.file.mark_access(self.dirty_access);
        }
    }
}

/// An immutable open description and its resolved cache. Cursor, contents
/// and length are acquired afresh on each operation.
pub struct ResidentFile<'a> {
    file: &'a File,
    cache: &'a CachedFile,
}

impl ResidentFile<'_> {
    /// Seek without lazy initialization or sleeping for cached files whose
    /// length is already known.
    #[inline(always)]
    pub fn try_cached_seek(&self, pos: SeekFrom) -> Option<u64> {
        let cache = self.cache;
        let mut position = self.file.position.as_ref()?.try_lock()?;
        let next = match pos {
            SeekFrom::Start(p) => p,
            SeekFrom::Current(delta) => position.checked_add_signed(delta)?,
            SeekFrom::End(delta) => {
                let len = cache.shared.cached_len.load(Ordering::Acquire);
                if len == LEN_UNKNOWN { return None; }
                len.checked_add_signed(delta)?
            }
        };
        *position = next;
        Some(next)
    }

    /// Read from a single resident cache page without invalidating its
    /// snapshot identity. A miss or failed copy leaves the cursor untouched.
    #[inline(always)]
    pub fn try_resident_read(
        &self, len: usize, at: Option<u64>, copy: impl FnOnce(&[u8]) -> bool,
    ) -> Option<usize> {
        if len == 0 || len > PAGE_SIZE || self.file.sync_writes { return None; }
        if !self.file.flags.contains(FileFlags::READ) { return None; }
        let cache = self.cache;
        let mut position = if at.is_none() { Some(self.file.position.as_ref()?.try_lock()?) } else { None };
        let offset = at.or_else(|| position.as_deref().copied())?;
        let mut pages = cache.shared.page_cache.try_lock()?;
        let eof = cache.shared.cached_len.load(Ordering::Acquire);
        if eof == LEN_UNKNOWN { return None; }
        if offset >= eof { return Some(0); }
        let count = (eof - offset).min(len as u64) as usize;
        let start = offset as usize & (PAGE_SIZE - 1);
        let end = start + count;
        if end > PAGE_SIZE { return None; }
        let pn = u32::try_from(offset / PAGE_SIZE as u64).ok()?;
        let page = pages.get_mut(pn)?;
        if !copy(&page.bytes()[start..end]) { return None; }
        if let Some(pos) = position.as_mut() {
            **pos = offset + count as u64;
            #[cfg(feature = "times")]
            self.file.mark_access(1);
        }
        Some(count)
    }

    /// A bounded write from one user page. The nonfaulting callback must
    /// either initialize the complete slice or leave it unchanged.
    #[cfg(feature = "ext4")]
    #[inline(always)]
    pub fn try_resident_write(
        &self, len: usize, at: Option<u64>, fill: impl FnOnce(&mut [u8]) -> bool,
    ) -> Option<usize> {
        if len == 0 || len > PAGE_SIZE || self.file.sync_writes || self.file.flags.contains(FileFlags::APPEND) {
            return None;
        }
        if !self.file.flags.contains(FileFlags::WRITE) { return None; }
        let cache = self.cache;
        let position = if at.is_none() { Some(self.file.position.as_ref()?.try_lock()?) } else { None };
        let offset = at.or_else(|| position.as_deref().copied())?;
        let start = offset as usize & (PAGE_SIZE - 1);
        if len > PAGE_SIZE - start { return None; }
        let end = offset.checked_add(len as u64)?;
        let pn = u32::try_from(offset / PAGE_SIZE as u64).ok()?;
        let mut pages = cache.shared.page_cache.try_lock()?;
        let old = cache.shared.cached_len.load(Ordering::Acquire);
        if old == LEN_UNKNOWN { return None; }
        if end > old {
            if offset != old { return None; }
            let inode = cache.staged.as_deref()?;
            debug_assert!(cache.shared.indexed);
            if start == 0 {
                // Only a new partial page exactly at EOF. The direct vector
                // must have spare storage so publication cannot allocate.
                if old == 0 || len == PAGE_SIZE || pn as usize >= DIRECT_PAGES
                    || pages.direct.len() != pn as usize
                    || pages.direct.len() == pages.direct.capacity()
                    || pages.is_full()
                    || old < cache.shared.on_disk_len.load(Ordering::Acquire)
                {
                    return None;
                }
                if !inode.try_fill_staged::<true>(old, end, || {
                    let Some(addr) = global_allocator().try_take_file_page() else { return false };
                    // SAFETY: the allocator transferred one initialized, owned
                    // PageCache frame. A failed copy drops the clean page.
                    let mut page = unsafe { PageCache::from_raw(addr, false) };
                    if !fill(&mut page.data()[..len]) { return false; }
                    page.dirty = true;
                    pages.direct.push(Some(page));
                    pages.count += 1;
                    true
                }) { return None; }
                #[cfg(feature = "profile")]
                crate::profile::inc_page_cache_miss();
            } else {
                let page = pages.get_mut(pn)?;
                if !inode.try_fill_staged::<false>(old, end, || fill(&mut page.data()[start..start + len])) {
                    return None;
                }
                page.dirty = true;
            }
            // The indexed cache retains its on-disk watermark until flush.
            cache.shared.cached_len.store(end, Ordering::Release);
        } else {
            let page = pages.get_mut(pn)?;
            if !fill(&mut page.data()[start..start + len]) { return None; }
            page.dirty = true;
            pages.repeat_proof = None;
        }
        if let Some(mut pos) = position { *pos = end; }
        #[cfg(feature = "times")]
        self.file.mark_access(3);
        Some(len)
    }

    /// Lock the file position and page cache once across a UP IRQ-off burst.
    /// No other task can run while the burst guard is live, and any exit
    /// releases both locks and flushes the deferred timestamp update.
    #[cfg(feature = "ext4")]
    #[inline]
    pub fn try_begin_burst(&self) -> Option<ResidentFileBurst<'_>> {
        if self.file.sync_writes {
            return None;
        }
        let cached_len = self.cache.shared.cached_len.load(Ordering::Acquire);
        if cached_len == LEN_UNKNOWN {
            return None;
        }
        let pos = match self.file.position.as_ref() {
            Some(m) => Some(m.try_lock()?),
            None => None,
        };
        let pages = self.cache.shared.page_cache.try_lock()?;
        Some(ResidentFileBurst {
            file: self.file,
            cache: self.cache,
            pos,
            pages,
            cached_len,
            dirty_access: 0,
            eof_pages: [0; 16],
            eof_base_pn: 0,
            eof_count: 0,
            eof_has_tail: false,
            eof_denied: false,
        })
    }
}

/// Locked position + page-cache guard for consecutive UP IRQ-off file ops.
#[cfg(feature = "ext4")]
pub struct ResidentFileBurst<'a> {
    file: &'a File,
    cache: &'a CachedFile,
    pos: Option<axsync::MutexGuard<'a, u64>>,
    pages: axsync::MutexGuard<'a, PageMap>,
    cached_len: u64,
    dirty_access: u8,
    eof_pages: [usize; 16],
    eof_base_pn: usize,
    eof_count: u8,
    eof_has_tail: bool,
    eof_denied: bool,
}

#[cfg(feature = "ext4")]
impl ResidentFileBurst<'_> {
    #[inline(always)]
    pub fn try_seek(&mut self, pos: SeekFrom) -> Option<u64> {
        let p = self.pos.as_mut()?;
        let next = match pos {
            SeekFrom::Start(v) => v,
            SeekFrom::Current(delta) => p.checked_add_signed(delta)?,
            SeekFrom::End(delta) => self.cached_len.checked_add_signed(delta)?,
        };
        **p = next;
        Some(next)
    }

    #[inline(always)]
    pub fn try_read(
        &mut self, len: usize, at: Option<u64>, copy: impl FnOnce(&[u8]) -> bool,
    ) -> Option<usize> {
        self.try_read_parts(len, at, |head, tail| tail.is_empty() && copy(head))
    }

    /// Read up to one page into a single destination. A non-aligned file
    /// offset can span two resident cache slots. Borrow both before copying
    /// and publish a new cursor only after the complete copy succeeds.
    #[inline(always)]
    pub fn try_read_parts(
        &mut self, len: usize, at: Option<u64>, copy: impl FnOnce(&[u8], &[u8]) -> bool,
    ) -> Option<usize> {
        if len == 0 || len > PAGE_SIZE || !self.file.flags.contains(FileFlags::READ) {
            return None;
        }
        let offset = match at {
            Some(off) => off,
            None => **self.pos.as_ref()?,
        };
        if offset >= self.cached_len {
            return Some(0);
        }
        let count = (self.cached_len - offset).min(len as u64) as usize;
        let start = offset as usize & (PAGE_SIZE - 1);
        let end = start + count;
        let pn = u32::try_from(offset / PAGE_SIZE as u64).ok()?;
        if end <= PAGE_SIZE {
            let page = self.pages.get_mut(pn)?;
            if !copy(&page.bytes()[start..end], &[]) {
                return None;
            }
        } else {
            let i = pn as usize;
            let pair = self.pages.direct.get(i..i.checked_add(2)?)?;
            let head = pair[0].as_ref()?;
            let tail = pair[1].as_ref()?;
            if !copy(&head.bytes()[start..], &tail.bytes()[..end - PAGE_SIZE]) {
                return None;
            }
            self.dirty_access |= 1;
        }
        if let Some(p) = self.pos.as_mut()
            && at.is_none()
        {
            **p = offset + count as u64;
            self.dirty_access |= 1;
        }
        Some(count)
    }

    #[inline(always)]
    pub fn try_read_multi(
        &mut self, len: usize, mut copy: impl FnMut(usize, &[u8]) -> bool,
    ) -> Option<usize> {
        if len == 0 || len > 4 * PAGE_SIZE || !self.file.flags.contains(FileFlags::READ) {
            return None;
        }
        let offset = **self.pos.as_ref()?;
        if offset >= self.cached_len {
            return Some(0);
        }
        let count = (self.cached_len - offset).min(len as u64) as usize;
        let first_pn = u32::try_from(offset / PAGE_SIZE as u64).ok()?;
        let last_pn = u32::try_from((offset + count as u64 - 1) / PAGE_SIZE as u64).ok()?;
        // A one-page scatter read can validate and borrow the same page
        // once. Do not publish the new cursor on a partial user fault.
        if first_pn == last_pn {
            let page = self.pages.get_mut(first_pn)?;
            let start = offset as usize & (PAGE_SIZE - 1);
            if !copy(0, &page.bytes()[start..start + count]) { return None; }
            **self.pos.as_mut()? = offset + count as u64;
            self.dirty_access |= 1;
            return Some(count);
        }
        // Under the same cache guard, borrow both direct slots before the
        // first copy. An absent slot leaves the destination untouched. Keep
        // the cursor unchanged if either user copy cannot complete.
        if last_pn - first_pn == 1 && (last_pn as usize) < DIRECT_PAGES {
            let pair = self.pages.direct.get(first_pn as usize..=last_pn as usize)?;
            let head = pair[0].as_ref()?;
            let tail = pair[1].as_ref()?;
            let start = offset as usize & (PAGE_SIZE - 1);
            let n = PAGE_SIZE - start;
            if !copy(0, &head.bytes()[start..]) || !copy(n, &tail.bytes()[..count - n]) {
                return None;
            }
            **self.pos.as_mut()? = offset + count as u64;
            self.dirty_access |= 1;
            return Some(count);
        }
        // Pre-verify all pages are resident before copying any bytes.
        for pn in first_pn..=last_pn {
            if self.pages.get_mut(pn).is_none() {
                return None;
            }
        }
        let mut done = 0usize;
        let mut cur_off = offset as usize;
        while done < count {
            let pn = (cur_off / PAGE_SIZE) as u32;
            let page_off = cur_off & (PAGE_SIZE - 1);
            let chunk = (count - done).min(PAGE_SIZE - page_off);
            let page = self.pages.get_mut(pn)?;
            if !copy(done, &page.bytes()[page_off..page_off + chunk]) {
                return None;
            }
            done += chunk;
            cur_off += chunk;
        }
        if let Some(p) = self.pos.as_mut() {
            **p = offset + count as u64;
            self.dirty_access |= 1;
        }
        Some(count)
    }

    #[inline(always)]
    pub fn try_write(
        &mut self, len: usize, at: Option<u64>, fill: impl FnOnce(&mut [u8]) -> bool,
    ) -> Option<usize> {
        if len == 0
            || len > PAGE_SIZE
            || self.file.flags.contains(FileFlags::APPEND)
            || !self.file.flags.contains(FileFlags::WRITE)
        {
            return None;
        }
        let offset = match at {
            Some(off) => off,
            None => **self.pos.as_ref()?,
        };
        let start = offset as usize & (PAGE_SIZE - 1);
        if len > PAGE_SIZE - start {
            return None;
        }
        let end = offset.checked_add(len as u64)?;
        let pn = u32::try_from(offset / PAGE_SIZE as u64).ok()?;
        let old = self.cached_len;
        if end > old {
            if offset != old {
                return None;
            }
            let inode = self.cache.staged.as_deref()?;
            if start == 0 {
                if old == 0
                    || len == PAGE_SIZE
                    || pn as usize >= DIRECT_PAGES
                    || self.pages.direct.len() != pn as usize
                    || self.pages.direct.len() == self.pages.direct.capacity()
                    || self.pages.is_full()
                    || old < self.cache.shared.on_disk_len.load(Ordering::Acquire)
                {
                    return None;
                }
                if !inode.try_fill_staged::<true>(old, end, || {
                    let Some(addr) = global_allocator().try_take_file_page() else {
                        return false;
                    };
                    let mut page = unsafe { PageCache::from_raw(addr, false) };
                    if !fill(&mut page.data()[..len]) {
                        return false;
                    }
                    page.dirty = true;
                    self.pages.direct.push(Some(page));
                    self.pages.count += 1;
                    true
                }) {
                    return None;
                }
                #[cfg(feature = "profile")]
                crate::profile::inc_page_cache_miss();
            } else {
                let page = self.pages.get_mut(pn)?;
                if !inode.try_fill_staged::<false>(old, end, || {
                    fill(&mut page.data()[start..start + len])
                }) {
                    return None;
                }
                page.dirty = true;
            }
            self.cached_len = end;
            self.cache.shared.cached_len.store(end, Ordering::Release);
        } else {
            let page = self.pages.get_mut(pn)?;
            if !fill(&mut page.data()[start..start + len]) {
                return None;
            }
            page.dirty = true;
            self.pages.repeat_proof = None;
        }
        if let Some(p) = self.pos.as_mut()
            && at.is_none()
        {
            **p = end;
        }
        self.dirty_access |= 3;
        Some(len)
    }

    /// Only complete file pages enter the assembly prefix. The burst lock
    /// prevents truncation; a partial last page goes through the regular
    /// EOF and extension checks. Every published slot is initialized, even
    /// when it denotes a hole (zero). The suffix is never read by assembly.
    /// Snapshot direct page pointers and position pointer for in-assembly
    /// `lseek`/`read`/`write`/`pread64`/`pwrite64` during a UP IRQ-off burst.
    #[inline]
    pub fn asm_snapshot(
        &mut self, out_pages: &mut [core::mem::MaybeUninit<usize>; 256],
    ) -> (*mut u64, u64, usize, u64) {
        let pos_ptr = match self.pos.as_mut() {
            Some(p) => &mut **p as *mut u64,
            None => core::ptr::null_mut(),
        };
        let n = self.pages.direct.len().min(out_pages.len())
            .min((self.cached_len / PAGE_SIZE as u64) as usize);
        for (dst, slot) in out_pages[..n].iter_mut().zip(self.pages.direct[..n].iter()) {
            dst.write(match slot.as_ref() {
                Some(page) => page.bytes().as_ptr() as usize,
                None => 0,
            });
        }
        let mut flags = 0u64;
        if self.file.flags.contains(FileFlags::READ) {
            flags |= 1;
        }
        if self.file.flags.contains(FileFlags::WRITE) && !self.file.flags.contains(FileFlags::APPEND) {
            flags |= 2;
        }
        (pos_ptr, self.cached_len, n, flags)
    }

    /// O(1) incremental refresh after a write extends EOF or appends a page.
    #[inline]
    pub fn asm_refresh_tail(
        &mut self, out_pages: &mut [core::mem::MaybeUninit<usize>; 256], old_pages_len: usize,
    ) -> (u64, usize) {
        let n = self.pages.direct.len().min(out_pages.len())
            .min((self.cached_len / PAGE_SIZE as u64) as usize);
        if n > old_pages_len {
            for i in old_pages_len..n {
                out_pages[i].write(match self.pages.direct[i].as_ref() {
                    Some(page) => page.bytes().as_ptr() as usize,
                    None => 0,
                });
            }
        }
        (self.cached_len, n)
    }

    #[inline(always)]
    pub fn current_pos(&self) -> Option<u64> {
        self.pos.as_deref().copied()
    }

    #[inline(always)]
    pub fn repeat_proof_range(&self) -> Option<(u64, u64)> {
        self.pages
            .repeat_proof
            .map(|p| (p.valid_start, p.valid_end.min(self.cached_len)))
            .filter(|(s, e)| s < e)
    }

    #[inline(always)]
    pub fn record_repeat_proof(&mut self, valid_start: u64, valid_end: u64, head: u64, period: [u64; 4]) {
        // An existing shared alias can change the bytes after this burst.
        if self.cache.shared.mapping_prepared.load(Ordering::Acquire) == MAPPING_MAY_WRITE {
            return;
        }
        if let Some(prev) = self.pages.repeat_proof
            && prev.valid_end == valid_start
            && prev.head == head
            && prev.period == period
        {
            self.pages.repeat_proof = Some(RepeatContentProof {
                valid_start: prev.valid_start,
                valid_end,
                head,
                period,
            });
        } else {
            self.pages.repeat_proof = Some(RepeatContentProof {
                valid_start,
                valid_end,
                head,
                period,
            });
        }
    }

    #[inline(always)]
    pub fn invalidate_repeat_proof(&mut self) {
        self.pages.repeat_proof = None;
    }

    #[inline(always)]
    pub fn cached_len(&self) -> u64 {
        self.cached_len
    }

    #[inline(always)]
    pub fn has_eof_window(&self) -> bool {
        self.eof_count != 0 || self.eof_has_tail
    }

    /// Pre-allocate up to 16 private zeroed pages and check staged ext4 quota
    /// so consecutive `write()` EOF appends stay in assembly. Uncommitted tail
    /// pages are never exposed in `pages.direct` or `cached_len`.
    #[inline]
    pub fn arm_eof_window(
        &mut self, out_pages: &mut [core::mem::MaybeUninit<usize>; 256], pages_len: usize,
    ) -> usize {
        debug_assert!(self.eof_count == 0 && !self.eof_has_tail);
        if self.eof_denied
            || !self.file.flags.contains(FileFlags::WRITE)
            || self.file.flags.contains(FileFlags::APPEND)
            || self.cached_len == 0
            || self.cached_len == LEN_UNKNOWN
            || self.cached_len < self.cache.shared.on_disk_len.load(Ordering::Acquire)
        {
            return pages_len;
        }
        let Some(inode) = self.cache.staged.as_deref() else {
            self.eof_denied = true;
            return pages_len;
        };
        let old = self.cached_len;
        let tail_off = old as usize & (PAGE_SIZE - 1);
        let tail_pn = (old / PAGE_SIZE as u64) as usize;
        let dir_len = self.pages.direct.len();
        let has_tail = if tail_off != 0 {
            if tail_pn != pages_len || dir_len != tail_pn + 1 || tail_pn >= out_pages.len() {
                return pages_len;
            }
            let Some(page) = self.pages.direct[tail_pn].as_mut() else {
                return pages_len;
            };
            out_pages[tail_pn].write(page.data().as_mut_ptr() as usize);
            true
        } else {
            if tail_pn != pages_len || dir_len != tail_pn {
                return pages_len;
            }
            false
        };
        let first_new_pn = dir_len;
        let spare_direct = self.pages.direct.capacity().saturating_sub(dir_len);
        let room_left = match self.pages.cap {
            Some(cap) => cap.saturating_sub(self.pages.count),
            None => 16,
        };
        let max_new = 16
            .min(out_pages.len().saturating_sub(first_new_pn))
            .min(DIRECT_PAGES.saturating_sub(first_new_pn))
            .min(spare_direct)
            .min(room_left);
        if max_new > 0 {
            let window_end = (first_new_pn + max_new) as u64 * PAGE_SIZE as u64;
            if inode.can_grow_staged(old, window_end) {
                let mut got = 0usize;
                for i in 0..max_new {
                    let Some(addr) = global_allocator().try_take_file_page() else {
                        break;
                    };
                    self.eof_pages[i] = addr;
                    out_pages[first_new_pn + i].write(addr);
                    got += 1;
                }
                self.eof_base_pn = first_new_pn;
                self.eof_count = got as u8;
                self.eof_has_tail = has_tail;
                return first_new_pn + got;
            }
        }
        if has_tail {
            let tail_end = (tail_pn + 1) as u64 * PAGE_SIZE as u64;
            if inode.can_grow_staged(old, tail_end) {
                self.eof_base_pn = first_new_pn;
                self.eof_has_tail = true;
                return first_new_pn;
            }
        }
        self.eof_denied = true;
        pages_len
    }

    /// Commit the written prefix `[cached_len, new_eof]` of the EOF window and
    /// return all unused reserved frames to the allocator.
    #[inline]
    pub fn commit_eof_window(&mut self, new_eof: u64) {
        if self.eof_count == 0 && !self.eof_has_tail {
            return;
        }
        let count = self.eof_count as usize;
        let has_tail = self.eof_has_tail;
        let base_pn = self.eof_base_pn;
        self.eof_count = 0;
        self.eof_has_tail = false;

        if new_eof > self.cached_len {
            let committed = self
                .cache
                .staged
                .as_deref()
                .is_some_and(|inode| inode.commit_staged_window(self.cached_len, new_eof));
            if committed {
                if has_tail && let Some(page) = self.pages.direct.get_mut(base_pn - 1).and_then(|s| s.as_mut()) {
                    page.dirty = true;
                }
                let end_pages = (new_eof as usize).div_ceil(PAGE_SIZE);
                let used = end_pages.saturating_sub(base_pn).min(count);
                for i in 0..used {
                    let addr = self.eof_pages[i];
                    self.eof_pages[i] = 0;
                    // SAFETY: addr was acquired from try_take_file_page and is zero-initialized.
                    let page = unsafe { PageCache::from_raw(addr, true) };
                    self.pages.direct.push(Some(page));
                    self.pages.count += 1;
                }
                #[cfg(feature = "profile")]
                for _ in 0..used {
                    crate::profile::inc_page_cache_miss();
                }
                self.cached_len = new_eof;
                self.cache.shared.cached_len.store(new_eof, Ordering::Release);
                self.dirty_access |= 3;
            }
        }
        for i in 0..count {
            let addr = self.eof_pages[i];
            if addr != 0 {
                self.eof_pages[i] = 0;
                // SAFETY: uncommitted frame from try_take_file_page; dropping returns it cleanly.
                let _ = unsafe { PageCache::from_raw(addr, false) };
            }
        }
    }

    /// Sync dirty flags and commit any staged EOF writes before leaving the burst.
    #[inline]
    pub fn finish_asm_eof(&mut self, new_eof: u64, flags: u64, pages_len: usize) {
        self.commit_eof_window(new_eof);
        self.finish_asm_dirty(flags, pages_len);
    }

    /// Sync dirty flags recorded by in-assembly file I/O before dropping the burst.
    #[inline]
    pub fn finish_asm_dirty(&mut self, flags: u64, pages_len: usize) {
        if flags & 0x200 != 0 {
            self.dirty_access |= 3;
            self.pages.repeat_proof = None;
            let n = pages_len.min(self.pages.direct.len());
            for slot in &mut self.pages.direct[..n] {
                if let Some(page) = slot.as_mut() {
                    page.dirty = true;
                    page.snapshot_id = None;
                }
            }
        } else if flags & 0x100 != 0 {
            self.dirty_access |= 1;
        }
    }
}

#[cfg(feature = "ext4")]
impl Drop for ResidentFileBurst<'_> {
    #[inline]
    fn drop(&mut self) {
        let count = self.eof_count as usize;
        for i in 0..count {
            let addr = self.eof_pages[i];
            if addr != 0 {
                self.eof_pages[i] = 0;
                let _ = unsafe { PageCache::from_raw(addr, false) };
            }
        }
        #[cfg(feature = "times")]
        if self.dirty_access != 0 {
            self.file.mark_access(self.dirty_access);
        }
    }
}

impl File {
    /// Nonblocking resident-page I/O for cached files (e.g. ext4). Never
    /// allocates, extends the file, or blocks on disk I/O.
    pub fn try_resident_cached_io(
        &self, write: bool, len: usize, at: Option<u64>,
        mut copy: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Option<usize> {
        if len == 0 || len > 4 * PAGE_SIZE || self.sync_writes { return None; }
        if write && self.flags.contains(FileFlags::APPEND) { return None; }
        let need = if write { FileFlags::WRITE } else { FileFlags::READ };
        let cache = self.ready_cached(need)?;
        let cached_len = cache.shared.cached_len.load(Ordering::Acquire);
        if cached_len == LEN_UNKNOWN { return None; }
        let mut position = if at.is_none() {
            Some(self.position.as_ref()?.try_lock()?)
        } else {
            None
        };
        let offset = at.or_else(|| position.as_deref().copied())?;
        let count = if write {
            let end = offset.checked_add(len as u64)?;
            if end > cached_len { return None; }
            len
        } else {
            let c = len.min(cached_len.saturating_sub(offset) as usize);
            if c == 0 { return Some(0); }
            c
        };
        let first_pn = u32::try_from(offset / PAGE_SIZE as u64).ok()?;
        let last_pn = u32::try_from((offset + count as u64 - 1) / PAGE_SIZE as u64).ok()?;
        let mut guard = cache.shared.page_cache.try_lock()?;
        // A single page needs no preflight pass. Hold the same page
        // reference through the copy and dirty-bit update, then publish
        // the shared cursor only for non-positioned I/O.
        if first_pn == last_pn {
            if write {
                guard.repeat_proof = None;
            }
            let page = guard.get_mut(first_pn)?;
            let slice = if write {
                page.data()
            } else {
                // SAFETY: caller's `copy` only reads when `write == false`.
                unsafe { core::slice::from_raw_parts_mut(page.addr.as_mut_ptr(), PAGE_SIZE) }
            };
            let start = offset as usize & (PAGE_SIZE - 1);
            if !copy(0, &mut slice[start..start + count]) {
                return None;
            }
            if write {
                page.dirty = true;
            }
            if let Some(mut pos) = position {
                *pos = offset + count as u64;
            }
            #[cfg(feature = "times")]
            if write || at.is_none() {
                self.mark_access(if write { 3 } else { 1 });
            }
            return Some(count);
        }
        for pn in first_pn..=last_pn {
            if guard.get_mut(pn).is_none() {
                return None;
            }
        }
        let mut copied = 0usize;
        for pn in first_pn..=last_pn {
            let within = if pn == first_pn { (offset % PAGE_SIZE as u64) as usize } else { 0 };
            let chunk = (count - copied).min(PAGE_SIZE - within);
            let page = guard.get_mut(pn).unwrap();
            let ok = copy(copied, &mut page.data()[within..within + chunk]);
            if !ok {
                if write && copied > 0 {
                    if let Some(ref mut pos) = position {
                        **pos = offset + copied as u64;
                    }
                    return Some(copied);
                }
                return None;
            }
            if write {
                page.dirty = true;
            }
            copied += chunk;
        }
        if let Some(ref mut pos) = position {
            **pos = offset + copied as u64;
        }
        Some(copied)
    }

    /// Seek without lazy initialization or sleeping. SEEK_END must
    /// observe the same published length as an append.
    pub fn try_memory_seek(&self, pos: SeekFrom) -> Option<u64> {
        let cache = self.ready_memory(FileFlags::empty())?;
        let mut position = self.position.as_ref()?.try_lock()?;
        let next = match pos {
            SeekFrom::Start(p) => p,
            SeekFrom::Current(delta) => position.checked_add_signed(delta)?,
            SeekFrom::End(delta) => {
                let state = cache.shared.memory.as_ref()?.try_lock()?;
                (state.as_ref()?.len as u64).checked_add_signed(delta)?
            }
        };
        *position = next;
        Some(next)
    }

    /// Lock position and memory-file state once across a bounded UP IRQ-off burst.
    /// Flushes the final length to the inode metadata when dropped.
    #[inline]
    pub fn try_begin_direct_mem_burst(&self) -> Option<DirectMemBurst<'_>> {
        if self.sync_writes || self.is_path() {
            return None;
        }
        let can_read = self.flags.contains(FileFlags::READ);
        let can_write = self.flags.contains(FileFlags::WRITE);
        if !can_read && !can_write {
            return None;
        }
        let cache = match &self.inner {
            OpenBackend::Ready(FileBackend::Cached(file)) if file.shared.memory.is_some() => file,
            OpenBackend::Lazy(_, once) => match once.get()? {
                FileBackend::Cached(file) if file.shared.memory.is_some() => file,
                _ => return None,
            },
            _ => return None,
        };
        let memory = cache.shared.memory.as_ref()?;
        let pos = self.position.as_ref()?.try_lock()?;
        let state = memory.try_lock()?;
        if state.is_none() {
            return None;
        }
        Some(DirectMemBurst {
            file: self,
            cache,
            pos,
            state,
            can_read,
            can_write,
            append: self.flags.contains(FileFlags::APPEND),
            dirty_len: None,
            dirty_access: 0,
        })
    }

    /// Nonblocking variant for a resident scalar or short vectored buffer.
    /// Never allocate an extent, wait for a mutex, or publish a partial append.
    pub fn try_resident_memory_io(
        &self, write: bool, len: usize, copy: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Option<usize> {
        if len > 4 * PAGE_SIZE { return None; }
        self.memory_io::<true>(write, len, None, copy)
    }

    /// Positioned variant of [`Self::try_resident_memory_io`].
    pub fn try_resident_memory_io_at(
        &self, write: bool, len: usize, at: u64, copy: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Option<usize> {
        if len > 4 * PAGE_SIZE { return None; }
        self.memory_io::<true>(write, len, Some(at), copy)
    }

    /// Direct streaming I/O on a memory inode. Callbacks must not fault,
    /// block, or re-enter the filesystem. None requests a normal retry.
    pub fn try_memory_io(
        &self, write: bool, len: usize, at: Option<u64>,
        copy: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Option<usize> {
        self.memory_io::<false>(write, len, at, copy)
    }

    fn memory_io<const RESIDENT: bool>(
        &self, write: bool, len: usize, at: Option<u64>,
        copy: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Option<usize> {
        if len == 0 || len > MEM_CHUNK || self.sync_writes { return None; }
        let need = if write { FileFlags::WRITE } else { FileFlags::READ };
        let cache = if RESIDENT {
            self.ready_memory(need)?
        } else {
            let FileBackend::Cached(file) = self.access(need).ok()? else { return None };
            file
        };
        let memory = cache.shared.memory.as_ref()?;
        // Positioned I/O must leave the shared open-file cursor untouched.
        let mut position = if at.is_none() {
            let pos = self.position.as_ref()?;
            Some(if RESIDENT { pos.try_lock()? } else { pos.lock() })
        } else {
            None
        };
        let mut state = if RESIDENT { memory.try_lock()? } else { memory.lock() };
        let data = state.as_mut()?;
        let offset = if write && self.flags.contains(FileFlags::APPEND) {
            data.len
        } else {
            usize::try_from(at.or_else(|| position.as_deref().copied())?).ok()?
        };
        if write && offset != data.len { return None; }
        let count = if write { len } else { len.min(data.len.saturating_sub(offset)) };
        if count == 0 { return Some(0); }
        let end = offset.checked_add(count)?;
        if end.div_ceil(PAGE_SIZE) > u32::MAX as usize { return None; }
        if RESIDENT && write {
            let (last, _, _) = memory_run_at(end - 1);
            if last >= data.runs.len() { return None; }
        }
        if !data.copy(offset, count, write, copy) { return None; }
        if write {
            let node = cache.inner.entry().as_file().ok()?;
            if RESIDENT {
                if !node.try_set_memory_len(end as u64) { return None; }
            } else {
                node.set_len(end as u64).ok()?;
            }
            data.len = end;
            let order = if RESIDENT && axhal::cpu_num() == 1 {
                Ordering::Relaxed
            } else {
                Ordering::Release
            };
            cache.shared.cached_len.store(end as u64, order);
            cache.shared.on_disk_len.store(end as u64, order);
        }
        if let Some(pos) = position.as_mut() {
            **pos = end as u64;
        }
        #[cfg(feature = "times")]
        self.mark_access(if write { 3 } else { 1 });
        Some(count)
    }

    /// Reads data from the current position, advancing the cursor.
    pub fn read(&self, dst: impl Write + IoBufMut) -> axio::Result<usize> {
        #[cfg(feature = "times")]
        self.mark_access(1);
        if let Some(pos) = self.position.as_ref() {
            let mut pos = pos.lock();
            self.read_at(dst, *pos).inspect(|n| {
                *pos += *n as u64;
            })
        } else {
            self.read_at(dst, 0)
        }
    }

    /// Writes data at the current position (or appends), advancing the cursor.
    pub fn write(&self, src: impl Read + IoBuf) -> axio::Result<usize> {
        if self.flags.contains(FileFlags::CONTROL) {
            return self.write_at(src, 0);
        }
        if let Some(pos) = self.position.as_ref() {
            let mut pos = pos.lock();
            if let Ok(f) = self.access(FileFlags::APPEND) {
                let (written, new_size) = f.append(src)?;
                *pos = new_size;
                self.finish_write(written)
            } else {
                self.write_at(src, *pos).inspect(|n| {
                    *pos += *n as u64;
                })
            }
        } else {
            self.write_at(src, 0)
        }
    }

    /// Flushes any internally buffered data. Currently a no-op.
    pub fn flush(&self) -> axio::Result {
        self.access(FileFlags::empty())?;
        Ok(())
    }
}

impl Read for &File {
    fn read(&mut self, buf: &mut [u8]) -> axio::Result<usize> {
        (*self).read(buf)
    }
}

impl Write for &File {
    fn write(&mut self, buf: &[u8]) -> axio::Result<usize> {
        (*self).write(buf)
    }

    fn flush(&mut self) -> axio::Result {
        (*self).flush()
    }
}

impl Seek for &File {
    fn seek(&mut self, pos: SeekFrom) -> axio::Result<u64> {
        self.access(FileFlags::empty())?;

        if let Some(guard) = self.position.as_ref() {
            let mut guard = guard.lock();
            if self.flags.contains(FileFlags::CONTROL) {
                return Ok(*guard);
            }
            let new_pos = match pos {
                SeekFrom::Start(pos) => pos,
                SeekFrom::End(off) => {
                    let size = self.access(FileFlags::empty())?.location().len()?;
                    size.checked_add_signed(off).ok_or(VfsError::InvalidInput)?
                }
                SeekFrom::Current(off) => guard
                    .checked_add_signed(off)
                    .ok_or(VfsError::InvalidInput)?,
            };
            *guard = new_pos;
            Ok(new_pos)
        } else {
            Ok(0)
        }
    }
}

impl Pollable for File {
    fn poll(&self) -> IoEvents {
        self.inner.location().poll()
    }

    fn register(&self, context: &mut Context<'_>, events: IoEvents) {
        self.inner.location().register(context, events)
    }
}

#[cfg(feature = "times")]
impl Drop for File {
    fn drop(&mut self) {
        let flags = self.access_flags.load(Ordering::Acquire);
        if flags != 0 {
            // Follow Linux relatime semantics for read-only closes: skip
            // writing atime to disk unless atime is older than mtime/ctime.
            if flags == 1
                && let Ok(meta) = self.inner.location().metadata()
                && meta.atime >= meta.mtime
                && meta.atime >= meta.ctime
            {
                return;
            }
            let mut update = axfs_ng_vfs::MetadataUpdate::default();
            let now = axhal::time::wall_time();
            if flags & 1 != 0 {
                update.atime = Some(now);
            }
            if flags & 2 != 0 {
                update.mtime = Some(now);
            }
            #[cfg(feature = "ext4")]
            if flags & 2 != 0
                && let Ok(inode) = self.inner.location().entry().downcast::<crate::fs::ext4::Inode>()
            {
                let backend = match &mut self.inner {
                    OpenBackend::Ready(backend) => Some(backend),
                    OpenBackend::Lazy(_, slot) => slot.get_mut(),
                };
                if let Some(FileBackend::Cached(cache)) = backend
                    && cache.shared.can_retain()
                    && inode.defer_close(cache, update.atime, now)
                {
                    return;
                }
                // One close event supplies both mtime and ctime, even when
                // the inode is ineligible for deferred timestamp writeback.
                if let Err(err) = inode.write_close_times(update.atime, now) {
                    warn!("Failed to update ext4 close times: {err:?}");
                }
                return;
            }
            if let Err(err) = self.inner.location().update_metadata(update) {
                warn!("Failed to update file times on drop: {err:?}");
            }
        }
    }
}
