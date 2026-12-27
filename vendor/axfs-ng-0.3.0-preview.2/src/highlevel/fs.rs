use alloc::{
    borrow::{Cow, ToOwned},
    collections::vec_deque::VecDeque,
    string::String,
    sync::Arc,
    vec::Vec,
};

use axfs_ng_vfs::{
    Location, Metadata, NodePermission, NodeType, VfsError, VfsResult,
    path::{Component, Components, Path, PathBuf},
};
use axio::{Read, Write};
use axsync::Mutex;
use spin::Once;

use super::File;

/// Maximum number of symlinks that will be followed during path resolution.
pub const SYMLINKS_MAX: usize = 40;

/// Global root filesystem context, initialized once during [`init_filesystems`](crate::init_filesystems).
pub static ROOT_FS_CONTEXT: Once<FsContext> = Once::new();

/// Readers can pin a coherent root/cwd pair without holding the updater's
/// mutex while they traverse the VFS. CLONE_FS shares this publication point.
pub struct SharedFsContext {
    published: kspin::SpinNoPreempt<Published>,
    writers: Mutex<()>,
}

// The most recent proof belongs to exactly this published root/cwd.
// Keeping it strong avoids Weak::upgrade + Arc::drop on every IRQ-off op.
struct Published {
    fs: Arc<FsContext>,
    recent: Option<Arc<Prefix>>,
}

impl SharedFsContext {
    fn new(fs: Arc<FsContext>) -> Self {
        Self {
            published: kspin::SpinNoPreempt::new(Published { fs, recent: None }),
            writers: Mutex::new(()),
        }
    }

    fn new_root() -> Self {
        // Empty scopes all start at the same immutable root/cwd. Each scope
        // still has its own writer lock, publication point and recent prefix.
        static ROOT: Once<Arc<FsContext>> = Once::new();
        let fs = ROOT.call_once(|| {
            Arc::new(ROOT_FS_CONTEXT.get().expect("Root FS context not initialized").clone())
        });
        Self::new(fs.clone())
    }

    /// Initialize a private child filesystem context for fork. The parent
    /// writer lock serializes with chdir just as it does for lock(). Future
    /// changes detach the root/cwd snapshot in FsContextGuard::deref_mut.
    pub fn fork_into(&self, target: &mut Arc<Self>) {
        let fs = {
            let _writer = self.writers.lock();
            self.snapshot()
        };
        // A fresh scope already allocated an independent publication point.
        // Never change a shared one if a different caller supplies it.
        if let Some(child) = Arc::get_mut(target) {
            *child.published.get_mut() = Published { fs, recent: None };
        } else {
            *target = Arc::new(Self::new(fs));
        }
    }

    pub fn snapshot(&self) -> Arc<FsContext> {
        self.published.lock().fs.clone()
    }

    /// Pin a directory proof in the same critical section as root/cwd.
    /// A hit needs no second cache lock, separator search or ancestor walk.
    #[inline]
    pub fn unlink_sibling(&self, path: &str) -> Option<VfsResult<()>> {
        self.unlink_sibling_at(path, path.rfind('/'))
    }

    /// Reuse the separator already found while copying the path from userspace.
    #[inline]
    pub fn unlink_sibling_at(&self, path: &str, separator: Option<usize>) -> Option<VfsResult<()>> {
        let Some(sep) = separator else {
            if path.is_empty() || matches!(path, "." | "..") {
                return None;
            }
            let dir = self.published.lock().fs.current_dir.clone();
            return Some(dir.unlink(path, false));
        };
        if path.as_bytes().get(sep) != Some(&b'/') {
            return None;
        }
        let (prefix, leaf) = (&path[..sep], &path[sep + 1..]);
        if leaf.is_empty() || matches!(leaf, "." | "..") {
            return None;
        }
        let cached = self.published.lock().recent.clone();
        if let Some(parent) = cached
            && parent.epoch == axfs_ng_vfs::path_epoch()
            && parent.same_bytes(prefix.as_bytes())
        {
            return Some(parent.dir.unlink(leaf, false));
        }
        self.refill_sibling(prefix, leaf)
    }

    /// Return a pinned directory and an owned kernel copy of its child name.
    ///
    /// # Safety
    /// Hold the UP interrupt and preemption guard. The loader must only
    /// perform fault-contained little-endian word loads. It must never
    /// schedule or reenter the filesystem while the prefix is borrowed.
    #[inline(always)]
    pub unsafe fn try_recent_create_parent<'a>(
        &self, load: impl FnMut(usize) -> Option<u64>, out: &'a mut [u8; 8],
    ) -> Option<(Location, axfs_ng_vfs::NameKey<'a>)> {
        if self.published.is_locked() { return None; }
        // SAFETY: UP with preemption and IRQs disabled, and `published` is unlocked.
        let guard = unsafe { &*self.published.as_mut_ptr() };
        let parent = guard.recent.as_deref()?;
        let key = parent.read_leaf(load, out)?;
        Some((parent.dir.clone(), key))
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    /// Pin the recent directory once. The publication lock must be released
    /// before the callback, which may make several independent edits.
    #[inline]
    pub fn with_recent_unlink<R>(&self, f: impl FnOnce(ResidentUnlink<'_>) -> R) -> Option<R> {
        let parent = self.published.try_lock()?.recent.clone()?;
        if !parent.ext4_fast { return None; }
        let dir = parent.dir.entry().as_dir().ok()?;
        let inode = dir.downcast_ref::<crate::fs::ext4::Inode>()?;
        Some(f(ResidentUnlink { parent: &parent, dir, inode }))
    }

    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    /// Non-blocking cross-directory `recent` switch from the 64x8 `PrefixCache`,
    /// immediately unlinking `leaf` in the switched directory without re-reading
    /// the user pathname or re-checking the prefix.
    ///
    /// # Safety
    /// Run only on UP with preemption and IRQs disabled. The loader must not
    /// block, schedule, reenter the filesystem, or modify the directory.
    #[inline]
    pub unsafe fn try_switch_and_unlink(
        &self,
        mut load: impl FnMut(usize) -> Option<u64>,
    ) -> Option<VfsResult<()>> {
        let mut buf = [0u8; 64];
        let mut len = None;
        for i in 0..8 {
            let word = load(i)?;
            let bytes = word.to_le_bytes();
            buf[i * 8..(i + 1) * 8].copy_from_slice(&bytes);
            // Fast check for any zero byte in word before scanning.
            let zeros = word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080;
            if zeros != 0 {
                len = Some(i * 8 + (zeros.trailing_zeros() as usize >> 3));
                break;
            }
        }
        let len = len?;
        let bytes = &buf[..len];
        let sep = bytes.iter().rposition(|&c| c == b'/')?;
        if sep == 0 {
            return None;
        }
        let prefix = &bytes[..sep];
        let leaf = &bytes[sep + 1..];
        if leaf.is_empty() || leaf == b"." || leaf == b".." {
            return None;
        }
        let epoch = axfs_ng_vfs::path_epoch();
        let (parent, old) = {
            let mut published = self.published.try_lock()?;
            let base = published.fs.prefix_base_bytes(prefix);
            let found = published.fs.prefixes.try_lock()?.find_bytes(base, prefix, epoch)?;
            if !found.ext4_fast || found.epoch != epoch {
                return None;
            }
            let old = core::mem::replace(&mut published.recent, Some(found.clone()));
            (found, old)
        };
        drop(old);
        let dir = parent.dir.entry().as_dir().ok()?;
        let inode = dir.downcast_ref::<crate::fs::ext4::Inode>()?;
        let leaf_str = core::str::from_utf8(leaf).ok()?;
        let key = axfs_ng_vfs::NameKey::new(leaf_str);
        // SAFETY: caller retains UP exclusion through this single edit.
        unsafe { dir.try_unlink_ephemeral_with(key, |k| inode.try_unlink_ephemeral_direct(k)) }
    }

    /// # Safety
    /// Run only on UP with preemption and IRQs disabled. The loader must
    /// not block, schedule, reenter the filesystem or modify the directory.
    #[inline(always)]
    pub unsafe fn try_recent_unlink(
        &self, load: impl FnMut(usize) -> Option<u64>,
    ) -> Option<VfsResult<()>> {
        let guard = self.published.try_lock()?;
        let parent = guard.recent.as_deref()?;
        if !parent.ext4_fast { return None; }
        let mut data = [0; 8];
        let leaf = parent.read_leaf(load, &mut data)?;
        let dir = parent.dir.entry().as_dir().ok()?;
        let inode = dir.downcast_ref::<crate::fs::ext4::Inode>()?;
        // SAFETY: the caller retains the UP guard through the VFS edit.
        unsafe { dir.try_unlink_ephemeral_with(leaf, |key| inode.try_unlink_ephemeral_direct(key)) }
    }

    /// Non-blocking `unlink_sibling_at` for IRQ-off ephemeral unlink fast paths.
    #[inline]
    pub fn try_unlink_sibling_irq_off(
        &self, path: &str, separator: Option<usize>,
    ) -> Option<VfsResult<()>> {
        let Some(sep) = separator else {
            if path.is_empty() || matches!(path, "." | "..") {
                return None;
            }
            let published = self.published.try_lock()?;
            return unsafe { published.fs.current_dir.try_unlink_ephemeral_leaf_irq_off(path) };
        };
        if path.as_bytes().get(sep) != Some(&b'/') {
            return None;
        }
        let (prefix, leaf) = (&path[..sep], &path[sep + 1..]);
        if leaf.is_empty() || matches!(leaf, "." | "..") {
            return None;
        }
        let published = self.published.try_lock()?;
        let parent = published.recent.as_deref()?;
        if parent.epoch == axfs_ng_vfs::path_epoch() && parent.same_bytes(prefix.as_bytes()) {
            if parent.ext4_fast
                && let Ok(dir) = parent.dir.entry().as_dir()
                && let Some(inode) = dir.downcast_ref::<crate::fs::ext4::Inode>()
            {
                return unsafe {
                    dir.try_unlink_ephemeral_with(axfs_ng_vfs::NameKey::new(leaf), |key| {
                        inode.try_unlink_ephemeral_direct(key)
                    })
                };
            }
            return unsafe { parent.dir.try_unlink_ephemeral_leaf_irq_off(leaf) };
        }
        None
    }

    /// Never refresh a stale prefix while interrupts are disabled.
    #[inline]
    pub fn try_create_parent_irq_off(&self, path: &str, separator: Option<usize>) -> Option<Location> {
        let published = self.published.try_lock()?;
        let Some(sep) = separator else {
            return Some(published.fs.current_dir.clone());
        };
        if sep == 0 || path.as_bytes().get(sep) != Some(&b'/') { return None; }
        let parent = published.recent.as_deref()?;
        if parent.epoch != axfs_ng_vfs::path_epoch() || !parent.same_bytes(&path.as_bytes()[..sep]) {
            return None;
        }
        Some(parent.dir.clone())
    }

    /// Fast lookup of the recently cached parent directory for `openat(O_CREAT)`.
    /// On a miss for `uid == 0` (`check_ancestors == false`), refills `recent` so
    /// subsequent creates and unlinks in the same directory hit in O(1).
    pub fn recent_parent_at(&self, path: &str, separator: Option<usize>) -> Option<Location> {
        let sep = separator?;
        if path.as_bytes().get(sep) != Some(&b'/') {
            return None;
        }
        let prefix = &path[..sep];
        if prefix.is_empty() {
            return None;
        }
        let (fs, base, epoch) = {
            let mut published = self.published.lock();
            if let Some(parent) = published.recent.as_deref()
                && parent.epoch == axfs_ng_vfs::path_epoch()
                && parent.same_bytes(prefix.as_bytes())
            {
                return Some(parent.dir.clone());
            }
            let fs = &published.fs;
            let base = fs.prefix_base(prefix);
            let epoch = axfs_ng_vfs::path_epoch();
            let found = fs.prefixes.lock().find(base, prefix, epoch);
            if let Some(parent) = found {
                let old = core::mem::replace(&mut published.recent, Some(parent.clone()));
                drop(published);
                drop(old);
                return (parent.epoch == axfs_ng_vfs::path_epoch()).then(|| parent.dir.clone());
            }
            (fs.clone(), base.clone(), epoch)
        };
        let parent = fs.walk_prefix_arc(&base, prefix, epoch, None)?;
        let old = {
            let mut published = self.published.lock();
            if Arc::ptr_eq(&published.fs, &fs) {
                core::mem::replace(&mut published.recent, Some(parent.clone()))
            } else {
                None
            }
        };
        drop(old);
        (parent.epoch == axfs_ng_vfs::path_epoch()).then(|| parent.dir.clone())
    }

    #[inline(never)]
    fn refill_sibling(&self, prefix: &str, leaf: &str) -> Option<VfsResult<()>> {
        if prefix.is_empty() {
            return None;
        }
        let (fs, base, epoch) = {
            let mut published = self.published.lock();
            let fs = &published.fs;
            let base = fs.prefix_base(prefix);
            let epoch = axfs_ng_vfs::path_epoch();
            let found = fs.prefixes.lock().find(base, prefix, epoch);
            if let Some(parent) = found {
                let old = core::mem::replace(&mut published.recent, Some(parent.clone()));
                drop(published);
                drop(old);
                if parent.epoch != axfs_ng_vfs::path_epoch() {
                    return None;
                }
                return Some(parent.dir.unlink(leaf, false));
            }
            (fs.clone(), base.clone(), epoch)
        };
        let parent = fs.walk_prefix_arc(&base, prefix, epoch, None)?;
        let old = {
            let mut published = self.published.lock();
            if Arc::ptr_eq(&published.fs, &fs) {
                core::mem::replace(&mut published.recent, Some(parent.clone()))
            } else {
                None
            }
        };
        drop(old);
        if parent.epoch != axfs_ng_vfs::path_epoch() {
            return None;
        }
        Some(parent.dir.unlink(leaf, false))
    }

    pub fn lock(&self) -> FsContextGuard<'_> {
        let writer = self.writers.lock();
        self.guard(writer)
    }

    pub fn try_lock(&self) -> Option<FsContextGuard<'_>> {
        Some(self.guard(self.writers.try_lock()?))
    }

    fn guard<'a>(&'a self, writer: axsync::MutexGuard<'a, ()>) -> FsContextGuard<'a> {
        FsContextGuard { owner: self, snapshot: self.snapshot(), changed: false, _writer: writer }
    }
}

pub struct FsContextGuard<'a> {
    owner: &'a SharedFsContext,
    snapshot: Arc<FsContext>,
    changed: bool,
    _writer: axsync::MutexGuard<'a, ()>,
}

impl core::ops::Deref for FsContextGuard<'_> {
    type Target = FsContext;
    fn deref(&self) -> &FsContext { &self.snapshot }
}

impl core::ops::DerefMut for FsContextGuard<'_> {
    fn deref_mut(&mut self) -> &mut FsContext {
        self.changed = true;
        Arc::make_mut(&mut self.snapshot)
    }
}

impl Drop for FsContextGuard<'_> {
    fn drop(&mut self) {
        if self.changed {
            // The old snapshot may own the last reference to a mount.
            let old = {
                let mut published = self.owner.published.lock();
                core::mem::swap(&mut published.fs, &mut self.snapshot);
                core::mem::take(&mut published.recent)
            };
            drop(old);
        }
    }
}

scope_local::scope_local! {
    /// Task-local filesystem context, defaulting to a clone of [`ROOT_FS_CONTEXT`].
    pub static FS_CONTEXT: Arc<SharedFsContext> =
        Arc::new(SharedFsContext::new_root());
}

/// A single entry returned by [`FsContext::read_dir`].
pub struct ReadDirEntry {
    /// Entry name (file or directory name, not the full path).
    pub name: String,
    /// Inode number.
    pub ino: u64,
    /// Type of the node (file, directory, symlink, etc.).
    pub node_type: NodeType,
    /// Byte offset inside the directory (used for seeking).
    pub offset: u64,
}

#[derive(Debug)]
struct Prefix {
    base: Location,
    path: String,
    // Retain the complete set hash as a negative filter for sibling paths.
    tag: u32,
    epoch: usize,
    ancestors: Vec<Location>,
    dir: Location,
    ext4_fast: bool,
    // Full initial words followed by one masked word, including the slash.
    // Prefixes longer than the buffer use the ordinary pathname reader.
    words: [u64; 7],
}

/// Immutable directory references for consecutive resident path probes.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub struct ResidentUnlink<'a> {
    parent: &'a Prefix,
    dir: &'a axfs_ng_vfs::DirNode,
    inode: &'a crate::fs::ext4::Inode,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub struct UnlinkBurst<'a> {
    parent: &'a Prefix,
    inode: &'a crate::fs::ext4::Inode,
    backend_only: &'a mut usize,
    complete_at: &'a mut Option<usize>,
    fs: &'a mut crate::fs::ext4::LwExt4Filesystem,
    remaining: usize,
    pending_removed: usize,
    flat_removed: usize,
    removed_sectors: u64,
    removed_dir_bytes: u64,
    prefix_idx: usize,
    prefix_shift: usize,
    prefix_mask: u64,
    w0: u64,
    w1: u64,
    w2: u64,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FlatUnlinkView {
    pub files_ptr: *mut u8,
    /// Direct byte cursors into the same pinned FlatFile array. The vector
    /// advances next_slot by one 16-byte slot, never past end_slot.
    pub next_slot: *mut u8,
    pub end_slot: *mut u8,
    /// Byte offset `prefix_idx * 8` into user path.
    pub tail_off: usize,
    /// Expected masked partial prefix word at `words[prefix_idx]` (0 when `prefix_shift == 0`).
    pub tail_word: u64,
    /// `64 - prefix_shift` when `prefix_shift > 40` (cross-word tail load needed), else `0`.
    pub rshift: usize,
    /// Exclusive bound on slot words for which the terminating NUL is
    /// visible after extracting the leaf, before any implicit zero padding.
    pub word_limit: u64,
    pub prefix_idx: usize,
    pub prefix_shift: usize,
    pub prefix_mask: u64,
    pub words: [u64; 6],
    pub index_ptr: *const u8,
    pub hash_mul: u64,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
impl FlatUnlinkView {
    pub const EMPTY: Self = Self {
        files_ptr: core::ptr::null_mut(),
        next_slot: core::ptr::null_mut(),
        end_slot: core::ptr::null_mut(),
        tail_off: 0,
        tail_word: 0,
        rshift: 0,
        word_limit: 0,
        prefix_idx: usize::MAX,
        prefix_shift: 0,
        prefix_mask: 0,
        words: [0; 6],
        index_ptr: core::ptr::null(),
        hash_mul: 0x9e37_79b9_7f4a_7c15,
    };
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
impl UnlinkBurst<'_> {
    /// Snapshot the active `FlatArena` for direct in-assembly `unlinkat`.
    #[inline]
    pub fn flat_asm_view(&mut self) -> Option<FlatUnlinkView> {
        if self.remaining == 0
            || self.prefix_idx > 6
            || (self.prefix_idx == 6 && self.prefix_shift != 0)
        {
            return None;
        }
        let (files_ptr, index_ptr, cursor, files_len) = self.fs.flat_asm_view()?;
        let files_len = files_len.min(cursor.saturating_add(self.remaining));
        let w = &self.parent.words;
        let tail_off = self.prefix_idx * 8;
        let tail_word = if self.prefix_shift != 0 { w[self.prefix_idx] & self.prefix_mask } else { 0 };
        let rshift = if self.prefix_shift > 40 { 64 - self.prefix_shift } else { 0 };
        Some(FlatUnlinkView {
            files_ptr,
            next_slot: files_ptr.wrapping_add(cursor * 16),
            end_slot: files_ptr.wrapping_add(files_len * 16),
            tail_off,
            tail_word,
            rshift,
            // Cross-word reads recover a full word. Otherwise at least one
            // of the unshifted bytes must be the actual trailing NUL.
            word_limit: 1u64 << if rshift != 0 { 56 } else { 56 - self.prefix_shift },
            prefix_idx: self.prefix_idx,
            prefix_shift: self.prefix_shift,
            prefix_mask: self.prefix_mask,
            words: [w[0], w[1], w[2], w[3], w[4], w[5]],
            index_ptr,
            hash_mul: 0x9e37_79b9_7f4a_7c15,
        })
    }

    /// Merge counters produced by the in-assembly `unlinkat` fast path back
    /// into this `UnlinkBurst`. Must be called at most once per snapshot.
    #[inline]
    pub fn commit_flat_asm_view(&mut self, view: &FlatUnlinkView) {
        // Convert back to a slot number once, after the final unlink.
        let cursor = view.next_slot.addr().saturating_sub(view.files_ptr.addr()) / 16;
        let (seq_removed, seq_sectors, seq_dir_bytes) = self.fs.commit_flat_asm_seq(cursor);
        self.remaining = self.remaining.saturating_sub(seq_removed);
        self.flat_removed += seq_removed;
        self.removed_sectors += seq_sectors;
        self.removed_dir_bytes += seq_dir_bytes;
    }

    #[inline(always)]
    pub unsafe fn try_unlink(&mut self, mut load: impl FnMut(usize) -> Option<u64>) -> Option<VfsResult<()>> {
        if self.remaining == 0 {
            return None;
        }
        let raw = if self.prefix_idx <= 2 {
            const HIGH: u64 = 0x8080_8080_8080_8080;
            const ONES: u64 = 0x0101_0101_0101_0101;
            let mut w = match self.prefix_idx {
                0 => load(0)?,
                1 => {
                    if load(0)? != self.w0 { return None; }
                    load(1)?
                }
                _ => {
                    if load(0)? != self.w0 || load(1)? != self.w1 { return None; }
                    load(2)?
                }
            };
            if self.prefix_shift != 0 {
                let expected = match self.prefix_idx {
                    0 => self.w0,
                    1 => self.w1,
                    _ => self.w2,
                };
                if (w & self.prefix_mask) != expected { return None; }
                let zeros = w.wrapping_sub(ONES) & !w & HIGH;
                w >>= self.prefix_shift;
                if zeros == 0 {
                    w |= load(self.prefix_idx + 1)? << (64 - self.prefix_shift);
                }
            }
            w
        } else {
            self.parent.read_leaf_word(load)?
        };
        if self.fs.try_retire_flat_burst_short(
            raw,
            &mut self.removed_sectors,
            &mut self.removed_dir_bytes,
            &mut self.flat_removed,
        ) {
            self.remaining -= 1;
            return Some(Ok(()));
        }
        let (word, hash) = axfs_ng_vfs::NameKey::probe_short(raw)?;
        if self.fs.try_retire_flat_hashed_short(
            word,
            hash,
            &mut self.removed_sectors,
            &mut self.removed_dir_bytes,
            &mut self.flat_removed,
        ) {
            self.remaining -= 1;
            return Some(Ok(()));
        }
        self.fs.try_retire_private_zero_short(word, hash)?;
        self.remaining -= 1;
        self.pending_removed += 1;
        Some(Ok(()))
    }
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
impl Drop for UnlinkBurst<'_> {
    #[inline]
    fn drop(&mut self) {
        let total = self.flat_removed + self.pending_removed;
        if total != 0 {
            self.fs.finish_unlink_burst(
                self.pending_removed,
                self.flat_removed,
                self.removed_sectors,
                self.removed_dir_bytes,
            );
            *self.backend_only -= total;
            if let Some(ep) = self.complete_at.as_mut() {
                *ep = ep.wrapping_add(total);
            }
            self.inode.advance_namespace_epoch(total);
        }
    }
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub struct CreateBurst<'a> {
    parent: &'a Prefix,
    inode: &'a crate::fs::ext4::Inode,
    parent_ino: u32,
    backend_only: &'a mut usize,
    complete_at: &'a mut Option<usize>,
    fs: &'a mut crate::fs::ext4::LwExt4Filesystem,
    now: core::time::Duration,
    created: usize,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FlatCreateView {
    pub files_ptr: *mut u8,
    pub index_ptr: *mut u8,
    pub files_len: usize,
    pub quota: usize,
    /// Masked prefix suffix, shared by all lookups in this burst.
    pub tail_word: u64,
    pub created: usize,
    /// Left shift of the second word when a short leaf can straddle a word.
    pub rshift: usize,
    pub free_fd: usize,
    pub expected_flags: usize,
    pub mode_mask: usize,
    pub hash_mul: u64,
    pub prefix_idx: usize,
    pub prefix_shift: usize,
    pub prefix_mask: u64,
    pub words: [u64; 6],
    pub excl_word: u64,
    // Rust-only fields (after slot 32):
    pub sectors: usize,
    pub block_budget: usize,
    pub block_mask: usize,
    pub sectors_per_block: usize,
    // P16 fast create-write fields (slots 37..40, read by trap.S):
    pub zero_buf_start: usize,
    pub zero_buf_len: usize,
    pub zero_scan_len: usize,
    /// Allocation for one fresh, empty file. Slot 40 stores sectors in
    /// the low byte and filesystem blocks in the remaining bits.
    pub zero_charge: usize,
    // B2 uniform-sectors tracker (slot 41): -1 unset, >=0 uniform, -2 mixed.
    pub uniform_sectors: isize,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
impl FlatCreateView {
    pub const EMPTY: Self = Self {
        files_ptr: core::ptr::null_mut(),
        index_ptr: core::ptr::null_mut(),
        files_len: 0,
        quota: 0,
        tail_word: 0,
        created: 0,
        rshift: 0,
        free_fd: usize::MAX,
        expected_flags: 0,
        mode_mask: 0,
        hash_mul: 0x9e37_79b9_7f4a_7c15,
        prefix_idx: usize::MAX,
        prefix_shift: 0,
        prefix_mask: 0,
        words: [0; 6],
        excl_word: 0,
        sectors: 0,
        block_budget: 0,
        block_mask: 0,
        sectors_per_block: 0,
        zero_buf_start: 0,
        zero_buf_len: 0,
        zero_scan_len: 0,
        zero_charge: 0,
        uniform_sectors: -1,
    };

    /// Arm the in-assembly `__NR_write` fast path for repeated verified zero buffers.
    #[inline(always)]
    pub fn set_zero_fast_view(&mut self, start: usize, len: usize, scan_len: usize) {
        if self.sectors_per_block.is_power_of_two()
            && self.sectors_per_block >= 2
            && start != 0
            && (start & 7) == 0
            && (len & 127) == 0
            && (scan_len & 127) == 0
            && scan_len <= len
            && (512..=16 * 1024).contains(&len)
        {
            // A write at offset zero with this exact length always incurs
            // the same charge. Only the remaining budget changes per file.
            let Some(end) = len.checked_add(self.block_mask) else { return };
            let sectors = (end & !self.block_mask) >> 9;
            if sectors == 0 || sectors > u8::MAX as usize {
                return;
            }
            let blocks = sectors >> self.sectors_per_block.trailing_zeros();
            if blocks == 0 {
                return;
            }
            self.zero_buf_start = start;
            self.zero_buf_len = len;
            self.zero_scan_len = scan_len;
            self.zero_charge = (blocks << 8) | sectors;
        }
    }

    /// Append a zero-filled run directly to the most recently created uncommitted slot.
    ///
    /// # Safety
    /// Must only be called while `self.created > 0`, `self.files_len > 0`, and
    /// `CreateBurst` holds exclusive UP access to the backing `FlatArena`.
    #[inline(always)]
    pub unsafe fn try_write_last_zeroes(&mut self, len: usize) -> Option<usize> {
        // SAFETY: the caller holds the uncommitted slot exclusively through
        // both operations. Use the same accounting as the scan-then-commit path.
        let plan = unsafe { self.prepare_last_zeroes(len)? };
        unsafe { self.commit_last_zeroes(plan) };
        Some(len)
    }

    /// Pre-validated plan for appending zeroes to the most recently created uncommitted slot.
    #[inline(always)]
    pub unsafe fn prepare_last_zeroes(&self, len: usize) -> Option<(*mut u8, u32, u8, usize, usize)> {
        if self.created == 0 || self.files_len == 0 || self.sectors_per_block == 0 {
            return None;
        }
        // FlatFile layout: word@0 (u64), size@8 (u32), mode@12 (u16), sectors@14 (u8), dir_bytes@15 (u8).
        let slot_ptr = unsafe { self.files_ptr.add((self.files_len - 1) * 16) };
        let cur_size = unsafe { slot_ptr.add(8).cast::<u32>().read() } as usize;
        if len > (16 * 1024usize).saturating_sub(cur_size) {
            return None;
        }
        let end = cur_size + len;
        let cur_sectors = unsafe { slot_ptr.add(14).read() } as usize;
        let new_sectors = ((end + self.block_mask) & !self.block_mask) >> 9;
        if new_sectors > u8::MAX as usize {
            return None;
        }
        let extra_sectors = new_sectors.saturating_sub(cur_sectors);
        let extra_blocks = if extra_sectors == 0 {
            0
        } else if self.sectors_per_block.is_power_of_two() {
            extra_sectors >> self.sectors_per_block.trailing_zeros()
        } else {
            extra_sectors / self.sectors_per_block
        };
        if extra_blocks > self.block_budget {
            return None;
        }
        Some((slot_ptr, end as u32, new_sectors as u8, extra_sectors, extra_blocks))
    }

    /// Commit a plan previously returned by `prepare_last_zeroes`.
    #[inline(always)]
    pub unsafe fn commit_last_zeroes(&mut self, plan: (*mut u8, u32, u8, usize, usize)) {
        let (slot_ptr, end, new_sectors, extra_sectors, extra_blocks) = plan;
        unsafe {
            slot_ptr.add(8).cast::<u32>().write(end);
            slot_ptr.add(14).write(new_sectors);
        }
        // Match the assembly writer's -1 (unknown) / -2 (mixed) states.
        // Without this, different Rust and assembly writes can average out
        // to an apparently uniform run and mischarge a partial unlink.
        let sectors = isize::from(new_sectors);
        if self.uniform_sectors != sectors {
            self.uniform_sectors = if self.uniform_sectors == -1 { sectors } else { -2 };
        }
        self.sectors += extra_sectors;
        self.block_budget -= extra_blocks;
    }

    /// Check whether a zero-filled write of `len` bytes fits the most recently
    /// created uncommitted slot without mutating it yet.
    #[inline(always)]
    pub unsafe fn can_write_last_zeroes(&self, len: usize) -> bool {
        if self.created == 0 || self.files_len == 0 || self.sectors_per_block == 0 {
            return false;
        }
        let slot_ptr = unsafe { self.files_ptr.add((self.files_len - 1) * 16) };
        let cur_size = unsafe { slot_ptr.add(8).cast::<u32>().read() } as usize;
        if len > (16 * 1024usize).saturating_sub(cur_size) {
            return false;
        }
        let end = cur_size + len;
        let cur_sectors = unsafe { slot_ptr.add(14).read() } as usize;
        let new_sectors = ((end + self.block_mask) & !self.block_mask) >> 9;
        if new_sectors > u8::MAX as usize {
            return false;
        }
        let extra_sectors = new_sectors.saturating_sub(cur_sectors);
        let extra_blocks = extra_sectors / self.sectors_per_block;
        extra_blocks <= self.block_budget
    }
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
impl CreateBurst<'_> {
    /// Pre-reserve a contiguous `FlatArena` range for direct in-assembly `openat`.
    #[inline]
    pub fn flat_create_view(
        &mut self,
        gid: u32,
        umask: u32,
        free_fd: usize,
        expected_flags: u32,
    ) -> Option<FlatCreateView> {
        let n = self.parent.path.len() + 1;
        if n > 56 {
            return None;
        }
        let prefix_idx = n / 8;
        let prefix_shift = (n & 7) * 8;
        if prefix_idx > 6 || (prefix_idx == 6 && prefix_shift != 0) {
            return None;
        }
        let prefix_mask = if prefix_shift != 0 { (1u64 << prefix_shift) - 1 } else { 0 };
        let (files_ptr, index_ptr, files_len, quota, _next_id, excl_word, block_budget, block_size) =
            self.fs.flat_create_view(self.parent_ino, gid, self.now)?;
        let w = &self.parent.words;
        Some(FlatCreateView {
            files_ptr,
            index_ptr,
            files_len,
            quota,
            tail_word: if prefix_shift == 0 { 0 } else { w[prefix_idx] & prefix_mask },
            created: 0,
            rshift: if prefix_shift > 40 { 64 - prefix_shift } else { 0 },
            free_fd,
            expected_flags: expected_flags as usize,
            mode_mask: (!umask & 0o7777) as usize,
            hash_mul: 0x9e37_79b9_7f4a_7c15,
            prefix_idx,
            prefix_shift,
            prefix_mask,
            words: [w[0], w[1], w[2], w[3], w[4], w[5]],
            excl_word,
            sectors: 0,
            block_budget,
            block_mask: (block_size as usize) - 1,
            sectors_per_block: (block_size as usize) >> 9,
            zero_buf_start: 0,
            zero_buf_len: 0,
            zero_scan_len: 0,
            zero_charge: 0,
            uniform_sectors: -1,
        })
    }

    /// Commit `FlatFile` slots created by assembly back into `CreateBurst`.
    /// Returns metadata for the last created slot if `view.created > 0`.
    #[inline]
    pub fn commit_flat_create_view(&mut self, view: &mut FlatCreateView) -> Option<(u32, u8, u64, u64, usize)> {
        if view.created == 0 {
            return None;
        }
        let created = view.created;
        // Only one- and two-byte leaves enter this view. Both have a
        // 12-byte aligned dirent. The backend advances the inode IDs.
        let dir_bytes = created * 12;
        let sectors = view.sectors;
        let uniform_sectors = view.uniform_sectors;
        view.created = 0;
        view.sectors = 0;
        view.uniform_sectors = -1;
        self.created += created;
        self.fs.commit_flat_create(view.files_len, created, dir_bytes, sectors, uniform_sectors)
    }

    #[inline(always)]
    pub unsafe fn try_stage(
        &mut self,
        load: impl FnMut(usize) -> Option<u64>,
        mode: u32,
        gid: u32,
    ) -> Option<(u32, u8, u64, u64)> {
        let raw = self.parent.read_leaf_word(load)?;
        let created = self.fs.try_stage_burst_short(self.parent_ino, raw, mode, gid, self.now)?;
        self.created += 1;
        Some(created)
    }

    #[inline(always)]
    pub fn try_append_zeroes(&mut self, id: u32, offset: usize, len: usize) -> bool {
        self.fs.try_append_burst_zeroes(id, offset, len, self.now)
    }

    #[inline]
    pub fn attach_creator(&mut self, id: u32, generation: &'static core::sync::atomic::AtomicU64) {
        self.fs.attach_burst_creator(id, generation);
    }

    #[inline]
    pub fn parent_location(&self) -> Location {
        self.parent.dir.clone()
    }
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
impl Drop for CreateBurst<'_> {
    #[inline]
    fn drop(&mut self) {
        if self.created != 0 {
            *self.backend_only += self.created;
            if let Some(ep) = self.complete_at.as_mut() {
                *ep = ep.wrapping_add(self.created);
            }
            self.inode.advance_namespace_epoch(self.created);
        }
    }
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
impl ResidentUnlink<'_> {
    /// Hoist all invariant checks once before entering a fast-trap create burst.
    ///
    /// # Safety
    /// Stay on UP with preemption and IRQs disabled until the returned
    /// `CreateBurst` is dropped. No other VFS operation may run meanwhile.
    #[inline(always)]
    pub unsafe fn try_begin_create_burst(&self) -> Option<CreateBurst<'_>> {
        if self.parent.epoch != axfs_ng_vfs::path_epoch() {
            return None;
        }
        let (parent_ino, epoch, fs) = unsafe { self.inode.try_borrow_burst_fs()? };
        let (backend_only, complete_at) = unsafe { self.dir.try_borrow_create_burst_children(epoch)? };
        let now = fs.burst_now();
        Some(CreateBurst {
            parent: self.parent,
            inode: self.inode,
            parent_ino,
            backend_only,
            complete_at,
            fs,
            now,
            created: 0,
        })
    }

    /// Hoist all invariant checks (epoch, lock state, empty dcache, parent_ino)
    /// once before entering a fast-trap unlink burst.
    ///
    /// # Safety
    /// Stay on UP with preemption and IRQs disabled until the returned
    /// `UnlinkBurst` is dropped. No other VFS operation may run meanwhile.
    #[inline(always)]
    pub unsafe fn try_begin_burst(&self) -> Option<UnlinkBurst<'_>> {
        if self.parent.epoch != axfs_ng_vfs::path_epoch() {
            return None;
        }
        let (parent_ino, epoch, fs) = unsafe { self.inode.try_borrow_burst_fs()? };
        if !fs.can_unlink_burst(parent_ino) {
            return None;
        }
        let (backend_only, complete_at) = unsafe { self.dir.try_borrow_burst_children(epoch)? };
        // The final unlink normally flushes the mount's retirement batch.
        // No other operation can add owners before this IRQ-off burst ends.
        let remaining = if fs.can_finish_flat_unlink(*backend_only, super::RetiredData::is_empty) {
            *backend_only
        } else {
            (*backend_only).saturating_sub(1)
        };
        let n = self.parent.path.len() + 1;
        let prefix_idx = n / 8;
        let prefix_shift = (n & 7) * 8;
        let prefix_mask = if prefix_shift != 0 { (1u64 << prefix_shift) - 1 } else { 0 };
        Some(UnlinkBurst {
            parent: self.parent,
            inode: self.inode,
            backend_only,
            complete_at,
            fs,
            remaining,
            pending_removed: 0,
            flat_removed: 0,
            removed_sectors: 0,
            removed_dir_bytes: 0,
            prefix_idx,
            prefix_shift,
            prefix_mask,
            w0: self.parent.words[0],
            w1: self.parent.words[1],
            w2: self.parent.words[2],
        })
    }

    /// # Safety
    /// Stay on UP with preemption and IRQs disabled since pinning. Do not
    /// change root or cwd. The loader must not block or reenter the VFS.
    #[inline(always)]
    pub unsafe fn try_unlink(&self, load: impl FnMut(usize) -> Option<u64>) -> Option<VfsResult<()>> {
        let mut data = [0; 8];
        // Recheck the epoch, the entire prefix and the leaf on every call.
        let leaf = self.parent.read_leaf(load, &mut data)?;
        // SAFETY: the caller retains UP exclusion through this single edit.
        unsafe { self.dir.try_unlink_ephemeral_with(leaf, |key| self.inode.try_unlink_ephemeral_direct(key)) }
    }
}

impl Prefix {
    /// Burst-mode variant of `read_leaf`: caller already verified `path_epoch`
    /// once on burst entry, and skips materializing `&str` or `[u8; 8]`.
    #[inline(always)]
    fn read_leaf_word(&self, mut load: impl FnMut(usize) -> Option<u64>) -> Option<u64> {
        const HIGH: u64 = 0x8080_8080_8080_8080;
        const ONES: u64 = 0x0101_0101_0101_0101;
        let n = self.path.len() + 1;
        if n > 56 { return None; }
        let i = n / 8;
        let mut word = 'probe: {
            macro_rules! probe {
                ($j:literal) => {{
                    let word = load($j)?;
                    if i == $j { break 'probe word; }
                    if word != self.words[$j] { return None; }
                }};
            }
            probe!(0);
            probe!(1);
            probe!(2);
            probe!(3);
            probe!(4);
            probe!(5);
            probe!(6);
            load(7)?
        };
        let shift = (n & 7) * 8;
        if shift != 0 {
            let mask = (1u64 << shift) - 1;
            if word & mask != self.words[i] { return None; }
            let zeros = word.wrapping_sub(ONES) & !word & HIGH;
            word >>= shift;
            if zeros == 0 {
                word |= load(i + 1)? << (64 - shift);
            }
        }
        Some(word)
    }

    /// The prefix was resolved without symlinks. Compare every byte through
    /// the separator, then accept one short ASCII component from the same
    /// loads. Never read the next word after a terminator or a fault.
    #[inline(always)]
    fn read_leaf<'a>(
        &self, mut load: impl FnMut(usize) -> Option<u64>, out: &'a mut [u8; 8],
    ) -> Option<axfs_ng_vfs::NameKey<'a>> {
        const HIGH: u64 = 0x8080_8080_8080_8080;
        const ONES: u64 = 0x0101_0101_0101_0101;
        let n = self.path.len() + 1;
        if n > 56 || self.epoch != axfs_ng_vfs::path_epoch() { return None; }
        let i = n / 8;
        // Probe in order at fixed offsets. A prefix word must match before
        // the next user load, including when the next word is on another page.
        let mut word = 'probe: {
            macro_rules! probe {
                ($j:literal) => {{
                    let word = load($j)?;
                    if i == $j { break 'probe word; }
                    if word != self.words[$j] { return None; }
                }};
            }
            probe!(0);
            probe!(1);
            probe!(2);
            probe!(3);
            probe!(4);
            probe!(5);
            probe!(6);
            load(7)?
        };
        let shift = (n & 7) * 8;
        if shift != 0 {
            let mask = (1u64 << shift) - 1;
            if word & mask != self.words[i] { return None; }
            let zeros = word.wrapping_sub(ONES) & !word & HIGH;
            word >>= shift;
            if zeros == 0 {
                word |= load(i + 1)? << (64 - shift);
            }
        }
        axfs_ng_vfs::NameKey::from_ascii_leaf(word, out)
    }

    /// Compare exactly the initialized prefix bytes. Both the short path
    /// buffer and most heap strings are word aligned. Use narrower aligned
    /// loads for the tail, never reading bytes beyond either string.
    #[inline(always)]
    fn same_bytes(&self, path: &[u8]) -> bool {
        let len = self.path.len();
        if path.len() != len {
            return false;
        }
        let left = self.path.as_ptr();
        let right = path.as_ptr();
        if (left.addr() | right.addr()) & 7 != 0 {
            return self.path.as_bytes() == path;
        }
        // Fast exact paths for common short directory prefixes (e.g. "/var/tmp").
        unsafe {
            if len == 8 {
                return left.cast::<u64>().read() == right.cast::<u64>().read();
            }
            if len == 4 {
                return left.cast::<u32>().read() == right.cast::<u32>().read();
            }
            if len == 16 {
                return left.cast::<u64>().read() == right.cast::<u64>().read()
                    && left.add(8).cast::<u64>().read() == right.add(8).cast::<u64>().read();
            }
            let mut i = 0;
            while len - i >= 8 {
                if left.add(i).cast::<u64>().read() != right.add(i).cast::<u64>().read() {
                    return false;
                }
                i += 8;
            }
            if len & 4 != 0 {
                if left.add(i).cast::<u32>().read() != right.add(i).cast::<u32>().read() {
                    return false;
                }
                i += 4;
            }
            if len & 2 != 0 {
                if left.add(i).cast::<u16>().read() != right.add(i).cast::<u16>().read() {
                    return false;
                }
                i += 2;
            }
            len & 1 == 0 || left.add(i).read() == right.add(i).read()
        }
    }

    #[inline(always)]
    fn matches(&self, base: &Location, path: &str, epoch: usize) -> bool {
        self.epoch == epoch && self.base.ptr_eq(base) && self.same_bytes(path.as_bytes())
    }
}

// SpinNoPreempt has no lock word on UP. Use a 64-set x 8-way set-associative
// cache with MRU promotion so sibling directories created before unlink do not
// conflict-evict each other. Validate the entire key (including cwd/root/epoch)
// and drop any evicted Arc outside the guard.
const PREFIX_SETS: usize = 64;
const PREFIX_WAYS: usize = 8;

#[derive(Debug)]
struct PrefixCache {
    sets: [[Option<Arc<Prefix>>; PREFIX_WAYS]; PREFIX_SETS],
}

impl Default for PrefixCache {
    fn default() -> Self {
        Self { sets: [const { [const { None }; PREFIX_WAYS] }; PREFIX_SETS] }
    }
}

impl PrefixCache {
    #[inline]
    fn tag(bytes: &[u8]) -> u32 {
        let mut key = bytes.len() as u32;
        if let Some(tail) = bytes.last_chunk::<4>() {
            // Four successive rotate-left-by-eight operations restore the
            // original length and put the tail bytes in big-endian order.
            key ^= u32::from_be_bytes(*tail);
        } else {
            for &b in bytes {
                key = key.rotate_left(8) ^ u32::from(b);
            }
        }
        key.wrapping_mul(0x9e37_79b1)
    }

    fn find(&mut self, base: &Location, path: &str, epoch: usize) -> Option<Arc<Prefix>> {
        self.find_bytes(base, path.as_bytes(), epoch)
    }

    #[inline]
    fn find_bytes(&mut self, base: &Location, path: &[u8], epoch: usize) -> Option<Arc<Prefix>> {
        self.find_ref(base, path, epoch).cloned()
    }

    #[inline]
    fn find_ref(&mut self, base: &Location, path: &[u8], epoch: usize) -> Option<&Arc<Prefix>> {
        let tag = Self::tag(path);
        let set = &mut self.sets[(tag >> 26) as usize];
        for i in 0..PREFIX_WAYS {
            let hit = set[i].as_ref().is_some_and(|e| {
                e.tag == tag && e.epoch == epoch && e.base.ptr_eq(base) && e.same_bytes(path)
            });
            if hit {
                if i != 0 {
                    set[..=i].rotate_right(1);
                }
                return set[0].as_ref();
            }
        }
        None
    }

    fn insert(&mut self, new: Arc<Prefix>) -> Option<Arc<Prefix>> {
        let set = &mut self.sets[(new.tag >> 26) as usize];
        for i in 0..PREFIX_WAYS {
            let same = set[i]
                .as_ref()
                .is_some_and(|e| e.tag == new.tag && e.matches(&new.base, &new.path, new.epoch));
            if same {
                let old = set[i].replace(new);
                if i != 0 {
                    set[..=i].rotate_right(1);
                }
                return old;
            }
        }
        set.rotate_right(1);
        set[0].replace(new)
    }
}

/// Provides `std::fs`-like interface.
#[derive(Debug, Clone)]
pub struct FsContext {
    root_dir: Location,
    current_dir: Location,
    prefixes: Arc<kspin::SpinNoPreempt<PrefixCache>>,
}

impl FsContext {
    /// Creates a new context with `root_dir` as both root and current directory.
    pub fn new(root_dir: Location) -> Self {
        Self {
            root_dir: root_dir.clone(),
            current_dir: root_dir,
            prefixes: Arc::new(kspin::SpinNoPreempt::new(PrefixCache::default())),
        }
    }

    /// Returns a reference to the root directory.
    pub fn root_dir(&self) -> &Location {
        &self.root_dir
    }

    /// Returns a reference to the current working directory.
    pub fn current_dir(&self) -> &Location {
        &self.current_dir
    }

    /// Changes the current working directory to `current_dir`.
    pub fn set_current_dir(&mut self, current_dir: Location) -> VfsResult<()> {
        current_dir.check_is_dir()?;
        self.current_dir = current_dir;
        Ok(())
    }

    /// Returns a new context that shares the same root but uses `current_dir` as
    /// the working directory.
    pub fn with_current_dir(&self, current_dir: Location) -> VfsResult<Self> {
        current_dir.check_is_dir()?;
        Ok(Self {
            root_dir: self.root_dir.clone(),
            current_dir,
            prefixes: self.prefixes.clone(),
        })
    }

    /// Resolve ordinary directory prefixes without following symlinks. Callers
    /// enforcing search permissions must check ancestors or restrict use to root.
    pub fn prefix_parent<'a>(&self, path: &'a str) -> Option<(Location, &'a str)> {
        self.checked_prefix(path,None)
    }

    /// Recheck search permissions on the original ancestor chain on cache hits.
    pub fn checked_prefix<'a>(&self,path:&'a str,check:Option<&dyn Fn(&Location)->bool>)
        -> Option<(Location,&'a str)> {
        let sep = path.as_bytes().iter().rposition(|&c| c == b'/')?;
        self.checked_parent(&path[..sep], &path[sep + 1..], check)
    }

    #[inline]
    fn prefix_base(&self, prefix: &str) -> &Location {
        self.prefix_base_bytes(prefix.as_bytes())
    }

    #[inline]
    fn prefix_base_bytes(&self, prefix: &[u8]) -> &Location {
        if prefix.first() == Some(&b'/') { &self.root_dir } else { &self.current_dir }
    }

    /// Creation checks search access to every ancestor before using a hit.
    pub fn checked_parent<'a>(
        &self, prefix: &str, leaf: &'a str, check: Option<&dyn Fn(&Location) -> bool>,
    ) -> Option<(Location, &'a str)> {
        if prefix.is_empty() || leaf.is_empty() || matches!(leaf, "." | "..") { return None; }
        let base = self.prefix_base(prefix);
        let epoch = axfs_ng_vfs::path_epoch();
        let hit = {
            let mut cache = self.prefixes.lock();
            let parent = cache.find_ref(base, prefix.as_bytes(), epoch);
            // Only clone the returned Location when the caller needs no
            // ancestor callback. Never run a permission probe under this lock.
            if check.is_none() && let Some(p) = parent {
                return (axfs_ng_vfs::path_epoch() == epoch).then(|| (p.dir.clone(), leaf));
            }
            parent.cloned()
        };
        if let Some(parent) = hit {
            if check.is_some_and(|f| !parent.ancestors.iter().all(f))
                || axfs_ng_vfs::path_epoch() != epoch
            {
                return None;
            }
            return Some((parent.dir.clone(), leaf));
        }
        self.walk_prefix(base, prefix, epoch, check).map(|dir| (dir, leaf))
    }

    #[inline(never)]
    fn walk_prefix(
        &self, base: &Location, prefix: &str, epoch: usize,
        check: Option<&dyn Fn(&Location) -> bool>,
    ) -> Option<Location> {
        self.walk_prefix_arc(base, prefix, epoch, check).map(|p| p.dir.clone())
    }

    #[inline(never)]
    fn walk_prefix_arc(
        &self, base: &Location, prefix: &str, epoch: usize,
        check: Option<&dyn Fn(&Location) -> bool>,
    ) -> Option<Arc<Prefix>> {
        // Fast path: if parent prefix is already cached at the same path epoch,
        // resolve only the final directory component instead of re-walking root.
        let trimmed = prefix.strip_prefix('/').unwrap_or(prefix);
        let parent_split = trimmed.rfind('/').map(|pos| {
            let parent_len = prefix.len() - (trimmed.len() - pos);
            (&prefix[..parent_len], &trimmed[pos + 1..])
        });
        if check.is_none()
            && let Some((parent_prefix, leaf)) = parent_split
            && !parent_prefix.is_empty()
            && !leaf.is_empty()
            && !matches!(leaf, "." | "..")
            && let Some(parent) = {
                // Keep only the owned prefix across lookup. Inserting its
                // child below takes the same cache lock again.
                let mut cache = self.prefixes.lock();
                cache.find(base, parent_prefix, epoch)
            }
            && matches!(parent.dir.filesystem().name(), "ext4" | "tmpfs")
        {
            let dir = parent.dir.lookup_no_follow(leaf).ok()?;
            if !dir.is_dir() || axfs_ng_vfs::path_epoch() != epoch {
                return None;
            }
            let mut ancestors = Vec::with_capacity(parent.ancestors.len() + 1);
            ancestors.extend(parent.ancestors.iter().cloned());
            ancestors.push(parent.dir.clone());
            let ext4_fast = !dir.may_be_mountpoint()
                && !dir.is_root_of_mount()
                && dir
                    .entry()
                    .as_dir()
                    .ok()
                    .and_then(|d| d.downcast_ref::<crate::fs::ext4::Inode>())
                    .is_some();
            let mut words = [0u64; 7];
            if prefix.len() < 56 {
                for (i, byte) in prefix.bytes().chain(core::iter::once(b'/')).enumerate() {
                    words[i / 8] |= u64::from(byte) << ((i & 7) * 8);
                }
            }
            let new = Arc::new(Prefix {
                ancestors,
                base: base.clone(),
                path: prefix.into(),
                tag: PrefixCache::tag(prefix.as_bytes()),
                epoch,
                dir,
                ext4_fast,
                words,
            });
            let old = {
                let mut cache = self.prefixes.lock();
                cache.insert(new.clone())
            };
            drop(old);
            return Some(new);
        }

        let mut ancestors = Vec::new();
        let mut dir = base.clone();
        let mut last_dir: Option<Location> = None;
        for component in trimmed.split('/') {
            if component.is_empty() || matches!(component, "." | "..")
                || !matches!(dir.filesystem().name(), "ext4" | "tmpfs") { return None; }
            if check.is_some_and(|f| !f(&dir)) { return None; }
            ancestors.push(dir.clone());
            last_dir = Some(dir.clone());
            dir = dir.lookup_no_follow(component).ok()?;
            if !dir.is_dir() { return None; }
        }
        if axfs_ng_vfs::path_epoch() != epoch { return None; }
        let ext4_fast = !dir.may_be_mountpoint()
            && !dir.is_root_of_mount()
            && dir
                .entry()
                .as_dir()
                .ok()
                .and_then(|d| d.downcast_ref::<crate::fs::ext4::Inode>())
                .is_some();
        let mut words = [0u64; 7];
        if prefix.len() < 56 {
            for (i, byte) in prefix.bytes().chain(core::iter::once(b'/')).enumerate() {
                words[i / 8] |= u64::from(byte) << ((i & 7) * 8);
            }
        }
        let parent_entry = if check.is_none()
            && let Some((parent_prefix, _)) = parent_split
            && !parent_prefix.is_empty()
            && let Some(pdir) = last_dir
            && ancestors.len() >= 2
        {
            let mut pwords = [0u64; 7];
            if parent_prefix.len() < 56 {
                for (i, byte) in parent_prefix.bytes().chain(core::iter::once(b'/')).enumerate() {
                    pwords[i / 8] |= u64::from(byte) << ((i & 7) * 8);
                }
            }
            Some(Arc::new(Prefix {
                ancestors: ancestors[..ancestors.len() - 1].to_vec(),
                base: base.clone(),
                path: parent_prefix.into(),
                tag: PrefixCache::tag(parent_prefix.as_bytes()),
                epoch,
                dir: pdir,
                ext4_fast: false,
                words: pwords,
            }))
        } else {
            None
        };
        let new = Arc::new(Prefix {
            ancestors, base: base.clone(), path: prefix.into(),
            tag: PrefixCache::tag(prefix.as_bytes()), epoch, dir, ext4_fast, words,
        });
        let (old1, old2) = {
            let mut cache = self.prefixes.lock();
            let o1 = parent_entry.map(|p| cache.insert(p));
            let o2 = cache.insert(new.clone());
            (o1, o2)
        };
        drop(old1);
        drop(old2);
        Some(new)
    }

    /// Attempts to resolve a possible symlink, at the current location (this
    /// assumes that `loc` is a child of current directory).
    pub fn try_resolve_symlink(
        &self,
        loc: Location,
        follow_count: &mut usize,
    ) -> VfsResult<Location> {
        if loc.node_type() != NodeType::Symlink {
            return Ok(loc);
        }
        if *follow_count >= SYMLINKS_MAX {
            return Err(VfsError::FilesystemLoop);
        }
        *follow_count += 1;
        let target = loc.read_link()?;
        if target.is_empty() {
            return Err(VfsError::NotFound);
        }
        self.resolve_components(PathBuf::from(target).components(), follow_count)
    }

    fn lookup(&self, dir: &Location, name: &str, follow_count: &mut usize) -> VfsResult<Location> {
        let loc = dir.lookup_no_follow(name)?;
        self.with_current_dir(dir.clone())?
            .try_resolve_symlink(loc, follow_count)
    }

    fn resolve_components(
        &self,
        components: Components,
        follow_count: &mut usize,
    ) -> VfsResult<Location> {
        let mut dir = self.current_dir.clone();
        for comp in components {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    dir = dir.parent().unwrap_or_else(|| self.root_dir.clone());
                }
                Component::RootDir => {
                    dir = self.root_dir.clone();
                }
                Component::Normal(name) => {
                    dir = self.lookup(&dir, name, follow_count)?;
                }
            }
        }
        Ok(dir)
    }

    fn resolve_inner<'a>(
        &self,
        path: &'a Path,
        follow_count: &mut usize,
    ) -> VfsResult<(Location, Option<&'a str>)> {
        if let Some((dir, leaf)) = self.prefix_parent(path.as_str()) { return Ok((dir, Some(leaf))); }
        let entry_name = path.file_name();
        let mut components = path.components();
        if entry_name.is_some() {
            components.next_back();
        }
        let dir = self.resolve_components(components, follow_count)?;
        dir.check_is_dir()?;
        Ok((dir, entry_name))
    }

    /// Resolves a path starting from `current_dir`.
    pub fn resolve(&self, path: impl AsRef<Path>) -> VfsResult<Location> {
        #[cfg(feature = "profile")]
        let _t0 = axhal::time::current_ticks();
        let mut follow_count = 0;
        let res = (|| {
            let (dir, name) = self.resolve_inner(path.as_ref(), &mut follow_count)?;
            match name {
                Some(name) => self.lookup(&dir, name, &mut follow_count),
                None => Ok(dir),
            }
        })();
        #[cfg(feature = "profile")]
        crate::profile::record_vfs_lookup(axhal::time::current_ticks().saturating_sub(_t0));
        res
    }

    /// Resolves a path starting from `current_dir` not following symlinks.
    pub fn resolve_no_follow(&self, path: impl AsRef<Path>) -> VfsResult<Location> {
        #[cfg(feature = "profile")]
        let _t0 = axhal::time::current_ticks();
        let res = (|| {
            let (dir, name) = self.resolve_inner(path.as_ref(), &mut 0)?;
            match name {
                Some(name) => dir.lookup_no_follow(name),
                None => Ok(dir),
            }
        })();
        #[cfg(feature = "profile")]
        crate::profile::record_vfs_lookup(axhal::time::current_ticks().saturating_sub(_t0));
        res
    }

    /// Taking current node as root directory, resolves a path starting from
    /// `current_dir`.
    ///
    /// Returns `(parent_dir, entry_name)`, where `entry_name` is the name of
    /// the entry.
    pub fn resolve_parent<'a>(&self, path: &'a Path) -> VfsResult<(Location, Cow<'a, str>)> {
        #[cfg(feature = "profile")]
        let _t0 = axhal::time::current_ticks();
        let res = (|| {
            let (dir, name) = self.resolve_inner(path, &mut 0)?;
            if let Some(name) = name {
                Ok((dir, Cow::Borrowed(name)))
            } else if let Some(parent) = dir.parent() {
                Ok((parent, Cow::Owned(dir.name().to_owned())))
            } else {
                Err(VfsError::InvalidInput)
            }
        })();
        #[cfg(feature = "profile")]
        crate::profile::record_vfs_lookup(axhal::time::current_ticks().saturating_sub(_t0));
        res
    }

    /// Resolves a path starting from `current_dir`, returning the parent
    /// directory and the name of the entry.
    ///
    /// This function requires that the entry does not exist and the parent
    /// exists. Note that, it does not perform an actual check to ensure the
    /// entry's non-existence. It simply raises an error if the entry name is
    /// not present in the path.
    pub fn resolve_nonexistent<'a>(&self, path: &'a Path) -> VfsResult<(Location, &'a str)> {
        #[cfg(feature = "profile")]
        let _t0 = axhal::time::current_ticks();
        let res = (|| {
            let (dir, name) = self.resolve_inner(path, &mut 0)?;
            if let Some(name) = name {
                Ok((dir, name))
            } else {
                Err(VfsError::InvalidInput)
            }
        })();
        #[cfg(feature = "profile")]
        crate::profile::record_vfs_lookup(axhal::time::current_ticks().saturating_sub(_t0));
        res
    }

    /// Retrieves metadata for the file.
    pub fn metadata(&self, path: impl AsRef<Path>) -> VfsResult<Metadata> {
        self.resolve(path)?.metadata()
    }

    /// Reads the entire contents of a file into a bytes vector.
    pub fn read(&self, path: impl AsRef<Path>) -> VfsResult<Vec<u8>> {
        let mut buf = Vec::new();
        let file = File::open(self, path.as_ref())?;
        (&file).read_to_end(&mut buf)?;
        Ok(buf)
    }

    /// Reads the entire contents of a file into a string.
    pub fn read_to_string(&self, path: impl AsRef<Path>) -> VfsResult<String> {
        String::from_utf8(self.read(path)?).map_err(|_| VfsError::InvalidData)
    }

    /// Writes a slice as the entire contents of a file.
    ///
    /// This function will create a file if it does not exist, and will entirely
    /// replace its contents if it does.
    pub fn write(&self, path: impl AsRef<Path>, buf: impl AsRef<[u8]>) -> VfsResult<()> {
        let file = File::create(self, path.as_ref())?;
        (&file).write_all(buf.as_ref())?;
        Ok(())
    }

    /// Returns an iterator over the entries in a directory.
    pub fn read_dir(&self, path: impl AsRef<Path>) -> VfsResult<ReadDir> {
        let dir = self.resolve(path)?;
        Ok(ReadDir {
            dir,
            buf: VecDeque::new(),
            offset: 0,
            ended: false,
        })
    }

    /// Removes a file from the filesystem.
    pub fn remove_file(&self, path: impl AsRef<Path>) -> VfsResult<()> {
        self.remove(path.as_ref(), false)
    }

    /// Removes a directory from the filesystem.
    pub fn remove_dir(&self, path: impl AsRef<Path>) -> VfsResult<()> {
        self.remove(path.as_ref(), true)
    }

    fn remove(&self, path: &Path, is_dir: bool) -> VfsResult<()> {
        #[cfg(feature = "profile")]
        let start = axhal::time::current_ticks();
        let parent = self.resolve_inner(path, &mut 0);
        #[cfg(feature = "profile")]
        crate::profile::record_vfs_lookup(axhal::time::current_ticks().saturating_sub(start));
        let (dir, name) = parent?;
        if let Some(name) = name {
            return dir.unlink(name, is_dir);
        }
        let err = if is_dir { VfsError::ResourceBusy } else { VfsError::IsADirectory };
        dir.parent().ok_or(err)?.unlink(dir.name(), is_dir)
    }

    /// Renames a file or directory to a new name, replacing the original file
    /// if `to` already exists.
    pub fn rename(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> VfsResult<()> {
        let (src_dir, src_name) = self.resolve_parent(from.as_ref())?;
        let (dst_dir, dst_name) = self.resolve_parent(to.as_ref())?;
        src_dir.rename(&src_name, &dst_dir, &dst_name)
    }

    /// Creates a new, empty directory at the provided path.
    pub fn create_dir(&self, path: impl AsRef<Path>, mode: NodePermission) -> VfsResult<Location> {
        let (dir, name) = self.resolve_nonexistent(path.as_ref())?;
        dir.create(name, NodeType::Directory, mode)
    }

    /// Creates a new hard link on the filesystem.
    pub fn link(
        &self,
        old_path: impl AsRef<Path>,
        new_path: impl AsRef<Path>,
    ) -> VfsResult<Location> {
        let old = self.resolve(old_path.as_ref())?;
        let (new_dir, new_name) = self.resolve_nonexistent(new_path.as_ref())?;
        new_dir.link(new_name, &old)
    }

    /// Creates a new symbolic link on the filesystem.
    pub fn symlink(
        &self,
        target: impl AsRef<str>,
        link_path: impl AsRef<Path>,
    ) -> VfsResult<Location> {
        let (dir, name) = self.resolve_nonexistent(link_path.as_ref())?;
        if dir.lookup_no_follow(name).is_ok() {
            return Err(VfsError::AlreadyExists);
        }
        let symlink = dir.create(name, NodeType::Symlink, NodePermission::default())?;
        symlink.entry().as_file()?.set_symlink(target.as_ref())?;
        Ok(symlink)
    }

    /// Returns the canonical, absolute form of a path.
    pub fn canonicalize(&self, path: impl AsRef<Path>) -> VfsResult<PathBuf> {
        self.resolve(path.as_ref())?.absolute_path()
    }
}

/// Iterator returned by [`FsContext::read_dir`].
pub struct ReadDir {
    dir: Location,
    buf: VecDeque<ReadDirEntry>,
    offset: u64,
    ended: bool,
}

impl ReadDir {
    /// Maximum number of entries to buffer per `read_dir` syscall.
    // TODO: tune this
    pub const BUF_SIZE: usize = 128;
}

impl Iterator for ReadDir {
    type Item = VfsResult<ReadDirEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }

        if self.buf.is_empty() {
            self.buf.clear();
            let result = self.dir.read_dir(
                self.offset,
                &mut |name: &str, ino: u64, node_type: NodeType, offset: u64| {
                    self.buf.push_back(ReadDirEntry {
                        name: name.to_owned(),
                        ino,
                        node_type,
                        offset,
                    });
                    self.offset = offset;
                    self.buf.len() < Self::BUF_SIZE
                },
            );

            // We handle errors only if we didn't get any entries
            if self.buf.is_empty() {
                if let Err(err) = result {
                    return Some(Err(err));
                }
                self.ended = true;
                return None;
            }
        }

        self.buf.pop_front().map(Ok)
    }
}
