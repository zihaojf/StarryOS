use alloc::{borrow::Cow, string::ToString, sync::Arc};
use core::{
    ffi::c_int,
    hint::likely,
    sync::atomic::{AtomicBool, Ordering},
    task::Context,
};

use axerrno::{AxError, AxResult};
use axfs::{FS_CONTEXT, FsContext};
use axfs_ng_vfs::{Location, Metadata, NodeFlags};
use axpoll::{IoEvents, Pollable};
use axsync::Mutex;
use axtask::future::blocking_io;
use linux_raw_sys::general::{AT_EMPTY_PATH, AT_FDCWD, AT_SYMLINK_NOFOLLOW};

use super::{FileLike, Kstat, get_file_like};
use crate::file::{IoDst, IoSrc};

pub fn with_fs<R>(dirfd: c_int, f: impl FnOnce(&FsContext) -> AxResult<R>) -> AxResult<R> {
    let fs = FS_CONTEXT.snapshot();
    if dirfd == AT_FDCWD {
        f(&fs)
    } else {
        let dir = Directory::from_fd(dirfd)?.inner.clone();
        f(&fs.with_current_dir(dir)?)
    }
}

pub enum ResolveAtResult {
    File(Location),
    Other(Arc<dyn FileLike>),
}

impl ResolveAtResult {
    pub fn into_file(self) -> Option<Location> {
        match self {
            Self::File(file) => Some(file),
            Self::Other(_) => None,
        }
    }

    pub fn stat(&self) -> AxResult<Kstat> {
        match self {
            Self::File(file) => file.metadata().map(|it| metadata_to_kstat(&it)),
            Self::Other(file_like) => file_like.stat(),
        }
    }
}

pub fn resolve_at(dirfd: c_int, path: Option<&str>, flags: u32) -> AxResult<ResolveAtResult> {
    match path {
        Some("") | None => {
            if flags & AT_EMPTY_PATH == 0 {
                return Err(AxError::NotFound);
            }
            let file_like = get_file_like(dirfd)?;
            let f = file_like.clone();
            Ok(if let Some(file) = f.downcast_ref::<File>() {
                ResolveAtResult::File(file.inner().backend()?.location().clone())
            } else if let Some(dir) = f.downcast_ref::<Directory>() {
                ResolveAtResult::File(dir.inner().clone())
            } else {
                ResolveAtResult::Other(file_like)
            })
        }
        Some(path) => with_fs(
            if path.starts_with('/') {
                AT_FDCWD
            } else {
                dirfd
            },
            |fs| {
                if flags & AT_SYMLINK_NOFOLLOW != 0 {
                    fs.resolve_no_follow(path)
                } else {
                    fs.resolve(path)
                }
                .map(ResolveAtResult::File)
            },
        ),
    }
}

pub fn metadata_to_kstat(metadata: &Metadata) -> Kstat {
    let ty = metadata.node_type as u8;
    let perm = metadata.mode.bits() as u32;
    let mode = ((ty as u32) << 12) | perm;
    Kstat {
        dev: metadata.device,
        ino: metadata.inode,
        mode,
        nlink: metadata.nlink as _,
        uid: metadata.uid,
        gid: metadata.gid,
        size: metadata.size,
        blksize: metadata.block_size as _,
        blocks: metadata.blocks,
        rdev: metadata.rdev,
        atime: metadata.atime,
        mtime: metadata.mtime,
        ctime: metadata.ctime,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamDevice { Other, Null, Zero }

impl StreamDevice {
    fn identify(file: &axfs::File) -> Self {
        use crate::pseudofs::{Device, dev};
        let loc = file.location();
        if loc.node_type() == axfs_ng_vfs::NodeType::CharacterDevice
            && let Ok(device) = loc.entry().downcast::<Device>()
        {
            let ops = device.inner().as_any();
            if ops.is::<dev::Null>() { return Self::Null; }
            if ops.is::<dev::Zero>() { return Self::Zero; }
        }
        Self::Other
    }
}

/// File wrapper for `axfs::fops::File`.
pub struct File {
    inner: axfs::File,
    node_flags: NodeFlags,
    device: StreamDevice,
    nonblock: AtomicBool,
}

impl File {
    pub fn new(inner: axfs::File) -> Self {
        Self {
            node_flags: inner.location().flags(),
            device: StreamDevice::identify(&inner),
            inner,
            nonblock: AtomicBool::new(false),
        }
    }

    /// Null and zero discard writes without reading any user pages. Use
    /// the device identity captured at open, including for dup and O_PATH.
    #[inline(always)]
    pub(crate) fn is_discard_device(&self) -> bool {
        self.device != StreamDevice::Other
            && !self.inner.is_path()
            && self.inner.flags().contains(axfs::FileFlags::WRITE)
    }

    #[inline(always)]
    pub(crate) fn is_zero_device(&self) -> bool {
        self.device == StreamDevice::Zero
            && !self.inner.is_path()
            && self.inner.flags().contains(axfs::FileFlags::READ)
    }

    pub(crate) fn discard(&self, buf: *const u8, len: usize) -> Option<AxResult<usize>> {
        if self.device == StreamDevice::Other { return None; }
        if self.inner.is_path() || !self.inner.flags().contains(axfs::FileFlags::WRITE) {
            return Some(Err(AxError::BadFileDescriptor));
        }
        if len != 0 && crate::mm::check_access(buf.addr(), len).is_err() {
            return Some(Err(AxError::BadAddress));
        }
        Some(Ok(len.min(0x7fff_f000)))
    }

    pub(crate) fn read_device(
        &self, buf: *mut u8, len: usize, guard: &kernel_guard::NoPreemptIrqSave,
    ) -> Option<AxResult<usize>> {
        if self.device == StreamDevice::Other { return None; }
        if self.inner.is_path() || !self.inner.flags().contains(axfs::FileFlags::READ) {
            return Some(Err(AxError::BadFileDescriptor));
        }
        if self.device == StreamDevice::Null || len == 0 { return Some(Ok(0)); }
        static ZERO: [u8; 4096] = [0; 4096];
        crate::mm::write_resident_guarded(buf, ZERO.get(..len)?, guard).then_some(Ok(len))
    }

    pub(crate) fn direct_memory(&self) -> bool {
        self.node_flags.contains(NodeFlags::DIRECT_MEMORY)
    }

    pub fn inner(&self) -> &axfs::File {
        &self.inner
    }
}

fn path_for(loc: &Location) -> Cow<'static, str> {
    loc.absolute_path()
        .map_or_else(|_| "<error>".into(), |f| Cow::Owned(f.to_string()))
}

impl FileLike for File {
    fn always_read_write_ready(&self) -> bool {
        self.node_flags.contains(NodeFlags::POLL_ALWAYS_READY)
    }

    fn read(&self, dst: &mut IoDst) -> AxResult<usize> {
        let inner = self.inner();
        if likely(
            self.node_flags
                .intersects(NodeFlags::BLOCKING | NodeFlags::POLL_ALWAYS_READY),
        ) {
            inner.read(dst)
        } else {
            blocking_io(self, IoEvents::IN, self.nonblocking(), || {
                inner.read(&mut *dst)
            })
        }
    }

    fn write(&self, src: &mut IoSrc) -> AxResult<usize> {
        let inner = self.inner();
        if likely(
            self.node_flags
                .intersects(NodeFlags::BLOCKING | NodeFlags::POLL_ALWAYS_READY),
        ) {
            inner.write(src)
        } else {
            blocking_io(self, IoEvents::OUT, self.nonblocking(), || {
                inner.write(&mut *src)
            })
        }
    }

    fn stat(&self) -> AxResult<Kstat> {
        Ok(metadata_to_kstat(&self.inner().location().metadata()?))
    }

    fn ioctl(&self, cmd: u32, arg: usize) -> AxResult<usize> {
        self.inner().backend()?.location().ioctl(cmd, arg)
    }

    fn set_nonblocking(&self, flag: bool) -> AxResult {
        self.nonblock.store(flag, Ordering::Release);
        Ok(())
    }

    fn nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    fn path(&self) -> Cow<'_, str> {
        path_for(self.inner.location())
    }

    fn from_fd(fd: c_int) -> AxResult<Arc<Self>>
    where
        Self: Sized + 'static,
    {
        get_file_like(fd)?.downcast_arc().map_err(|any| {
            if any.is::<Directory>() {
                AxError::IsADirectory
            } else {
                AxError::BrokenPipe
            }
        })
    }
}
impl Pollable for File {
    fn poll(&self) -> IoEvents {
        self.inner().location().poll()
    }

    fn register(&self, context: &mut Context<'_>, events: IoEvents) {
        self.inner().location().register(context, events);
    }
}

/// Directory wrapper for `axfs::fops::Directory`.
pub struct Directory {
    inner: Location,
    pub offset: Mutex<u64>,
}

impl Directory {
    pub fn new(inner: Location) -> Self {
        Self {
            inner,
            offset: Mutex::new(0),
        }
    }

    /// Get the inner node of the directory.
    pub fn inner(&self) -> &Location {
        &self.inner
    }
}

impl FileLike for Directory {
    fn read(&self, _dst: &mut IoDst) -> AxResult<usize> {
        Err(AxError::IsADirectory)
    }

    fn write(&self, _src: &mut IoSrc) -> AxResult<usize> {
        Err(AxError::BadFileDescriptor)
    }

    fn stat(&self) -> AxResult<Kstat> {
        Ok(metadata_to_kstat(&self.inner.metadata()?))
    }

    fn path(&self) -> Cow<'_, str> {
        path_for(&self.inner)
    }

    fn from_fd(fd: c_int) -> AxResult<Arc<Self>> {
        get_file_like(fd)?
            .downcast_arc()
            .map_err(|_| AxError::NotADirectory)
    }
}
impl Pollable for Directory {
    fn poll(&self) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }

    fn register(&self, _context: &mut Context<'_>, _events: IoEvents) {}
}
