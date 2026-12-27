pub mod epoll;
pub mod event;
mod ephemeral;
pub(crate) use ephemeral::Ephemeral;
mod fs;
mod table;
pub use table::FileTable;
mod net;
mod pidfd;
mod pipe;
pub(crate) use pipe::LocalRead;
pub mod signalfd;

use alloc::{borrow::Cow, sync::Arc};
use core::{ffi::c_int, time::Duration};

use axerrno::{AxError, AxResult};
use axfs::{FS_CONTEXT, OpenOptions};
use axfs_ng_vfs::DeviceId;
use axio::prelude::*;
use axpoll::{IoEvents, Pollable};
use axtask::current;
use downcast_rs::{DowncastSync, impl_downcast};
use linux_raw_sys::general::{RLIMIT_NOFILE, stat, statx, statx_timestamp};
use crate::task::NoPreemptRwLock as RwLock;

pub use self::{
    fs::{Directory, File, metadata_to_kstat, resolve_at, with_fs},
    net::Socket,
    pidfd::PidFd,
    pipe::Pipe,
};
use crate::task::AsThread;

#[derive(Debug, Clone, Copy)]
pub struct Kstat {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub blksize: u32,
    pub blocks: u64,
    pub rdev: DeviceId,
    pub atime: Duration,
    pub mtime: Duration,
    pub ctime: Duration,
}

impl Default for Kstat {
    fn default() -> Self {
        Self {
            dev: 0,
            ino: 1,
            nlink: 1,
            mode: 0,
            uid: 1,
            gid: 1,
            size: 0,
            blksize: 4096,
            blocks: 0,
            rdev: DeviceId::default(),
            atime: Duration::default(),
            mtime: Duration::default(),
            ctime: Duration::default(),
        }
    }
}

impl From<Kstat> for stat {
    fn from(value: Kstat) -> Self {
        // SAFETY: valid for stat
        let mut stat: stat = unsafe { core::mem::zeroed() };
        stat.st_dev = value.dev as _;
        stat.st_ino = value.ino as _;
        stat.st_nlink = value.nlink as _;
        stat.st_mode = value.mode as _;
        stat.st_uid = value.uid as _;
        stat.st_gid = value.gid as _;
        stat.st_size = value.size as _;
        stat.st_blksize = value.blksize as _;
        stat.st_blocks = value.blocks as _;
        stat.st_rdev = value.rdev.0 as _;

        stat.st_atime = value.atime.as_secs() as _;
        stat.st_atime_nsec = value.atime.subsec_nanos() as _;
        stat.st_mtime = value.mtime.as_secs() as _;
        stat.st_mtime_nsec = value.mtime.subsec_nanos() as _;
        stat.st_ctime = value.ctime.as_secs() as _;
        stat.st_ctime_nsec = value.ctime.subsec_nanos() as _;

        stat
    }
}

impl From<Kstat> for statx {
    fn from(value: Kstat) -> Self {
        // SAFETY: valid for statx
        let mut statx: statx = unsafe { core::mem::zeroed() };
        statx.stx_blksize = value.blksize as _;
        statx.stx_attributes = value.mode as _;
        statx.stx_nlink = value.nlink as _;
        statx.stx_uid = value.uid as _;
        statx.stx_gid = value.gid as _;
        statx.stx_mode = value.mode as _;
        statx.stx_ino = value.ino as _;
        statx.stx_size = value.size as _;
        statx.stx_blocks = value.blocks as _;
        statx.stx_rdev_major = value.rdev.major();
        statx.stx_rdev_minor = value.rdev.minor();

        fn time_to_statx(time: &Duration) -> statx_timestamp {
            statx_timestamp {
                tv_sec: time.as_secs() as _,
                tv_nsec: time.subsec_nanos() as _,
                __reserved: 0,
            }
        }
        statx.stx_atime = time_to_statx(&value.atime);
        statx.stx_ctime = time_to_statx(&value.ctime);
        statx.stx_mtime = time_to_statx(&value.mtime);

        statx.stx_dev_major = (value.dev >> 32) as _;
        statx.stx_dev_minor = value.dev as _;

        statx
    }
}

pub trait WriteBuf: Write + IoBufMut {}
impl<T: Write + IoBufMut> WriteBuf for T {}
pub type IoDst<'a> = dyn WriteBuf + 'a;

pub trait ReadBuf: Read + IoBuf {}
impl<T: Read + IoBuf> ReadBuf for T {}
pub type IoSrc<'a> = dyn ReadBuf + 'a;

#[allow(dead_code)]
pub trait FileLike: Pollable + DowncastSync {
    fn readiness(&self) -> IoEvents {
        self.poll()
    }

    fn poll_in_batch(&self, _network_polled: &mut bool) -> IoEvents {
        self.poll()
    }

    fn register_in_batch(
        &self,
        cx: &mut core::task::Context<'_>,
        events: IoEvents,
        _network_registered: &mut u64,
    ) {
        self.register(cx, events);
    }

    fn read(&self, _dst: &mut IoDst) -> AxResult<usize> {
        Err(AxError::InvalidInput)
    }

    fn write(&self, _src: &mut IoSrc) -> AxResult<usize> {
        Err(AxError::InvalidInput)
    }

    fn stat(&self) -> AxResult<Kstat> {
        Ok(Kstat::default())
    }

    fn path(&self) -> Cow<'_, str>;

    fn ioctl(&self, _cmd: u32, _arg: usize) -> AxResult<usize> {
        Err(AxError::NotATty)
    }

    /// True only when poll() always returns exactly IN | OUT for this open file.
    fn always_read_write_ready(&self) -> bool {
        false
    }

    fn nonblocking(&self) -> bool {
        false
    }

    fn set_nonblocking(&self, _nonblocking: bool) -> AxResult {
        Ok(())
    }

    fn from_fd(fd: c_int) -> AxResult<Arc<Self>>
    where
        Self: Sized + 'static,
    {
        get_file_like(fd)?
            .downcast_arc()
            .map_err(|_| AxError::InvalidInput)
    }

    fn add_to_fd_table(self, cloexec: bool) -> AxResult<c_int>
    where
        Self: Sized + 'static,
    {
        add_file_like(Arc::new(self), cloexec)
    }
}
impl_downcast!(sync FileLike);

#[derive(Clone)]
pub(crate) enum DescriptorFile {
    Pipe(pipe::PipeDescriptor),
    Ephemeral(Ephemeral),
    // An open File remains concrete for borrowed I/O. It owns exactly the
    // same open description as a type-erased Arc, including for dup and fork.
    Fs(Arc<File>),
    Other(Arc<dyn FileLike>),
}

impl DescriptorFile {
    #[inline(always)]
    pub(crate) fn as_file(&self) -> Option<&File> {
        match self {
            Self::Fs(file) => Some(file),
            // FileLike objects may also be installed outside openat.
            Self::Other(file) => file.downcast_ref::<File>(),
            _ => None,
        }
    }

    fn always_ready(&self) -> bool {
        match self {
            Self::Ephemeral(_) => true,
            Self::Pipe(_) => false,
            Self::Fs(file) => file.always_read_write_ready(),
            Self::Other(file) => file.always_read_write_ready(),
        }
    }

    #[inline]
    pub(crate) fn readiness(&self) -> IoEvents {
        match self {
            Self::Ephemeral(_) => IoEvents::IN | IoEvents::OUT,
            Self::Pipe(pipe) => pipe.readiness(),
            Self::Fs(file) => file.readiness(),
            Self::Other(file) => file.readiness(),
        }
    }

    // Pin before dropping the table guards. Promotion can sleep, so it
    // must never happen under a spin guard or in the local pipe section.
    pub(crate) fn pin(&self) -> Self {
        match self {
            Self::Pipe(pipe) => Self::Other(pipe.endpoint.clone()),
            // The pinned slow path also serves direct-memory writes.
            Self::Fs(file) => Self::Other(file.clone()),
            other => other.clone(),
        }
    }

    pub(crate) fn into_file(self) -> Arc<dyn FileLike> {
        match self {
            Self::Pipe(pipe) => pipe.endpoint,
            Self::Ephemeral(handle) => handle.file(),
            Self::Fs(file) => file,
            Self::Other(file) => file,
        }
    }

    pub(crate) fn write(self, mut src: crate::mm::VmBytes) -> AxResult<usize> {
        match self {
            Self::Ephemeral(handle) => handle.write(&mut src),
            Self::Pipe(pipe) => pipe.write(&mut src),
            entry @ (Self::Fs(_) | Self::Other(_)) => {
                let file = entry.into_file();
                if let Some(f) = file.downcast_ref::<File>()
                    && let Some(result) = f.discard(src.ptr, src.len)
                {
                    return result;
                }
                file.write(&mut src)
            }
        }
    }
}

#[derive(Clone)]
pub struct FileDescriptor {
    pub(crate) inner: DescriptorFile,
    pub cloexec: bool,
}

pub type SharedFileTable = Arc<RwLock<FileTable>>;

// SAFETY: UP, IRQs and preemption disabled. A suspended writer can own either
// lock; retry after leaving this section in that case. No reference escapes.
#[inline]
pub(crate) unsafe fn local_descriptor<T>(
    fd: i32, op: impl FnOnce(&DescriptorFile) -> T,
) -> Option<T> {
    // SAFETY: forward the same local, nonblocking descriptor borrow.
    unsafe { local_thread_descriptor(current().as_thread(), fd, op) }
}

/// Reuse the user loop's thread handle. The table itself is looked up
/// anew because a task may unshare it or a sibling may reuse the fd.
///
/// # Safety
/// As for local_descriptor, on the current thread only.
#[inline]
pub(crate) unsafe fn local_thread_descriptor<T>(
    thread: &crate::task::Thread, fd: i32, op: impl FnOnce(&DescriptorFile) -> T,
) -> Option<T> {
    debug_assert!(axtask::SINGLE_CPU && !axhal::asm::irqs_enabled());
    use core::sync::atomic::Ordering;
    let outer = &thread.file_table;
    if outer.writer_count() != 0 { return None; }
    core::sync::atomic::compiler_fence(Ordering::Acquire);
    let inner = unsafe { &*outer.as_mut_ptr() };
    if inner.writer_count() != 0 { return None; }
    core::sync::atomic::compiler_fence(Ordering::Acquire);
    unsafe { &*inner.as_mut_ptr() }.get(fd as usize).map(|entry| op(&entry.inner))
}

/// # Safety
/// Use the running thread at a UP syscall boundary with IRQs and preemption
/// disabled. As in local_thread_descriptor, the callback must not block,
/// re-enter the descriptor table or retain references beyond this borrow.
#[inline]
pub(crate) unsafe fn with_local_files<T>(
    thread: &crate::task::Thread,
    op: impl FnOnce(&FileTable) -> T,
) -> Option<T> {
    debug_assert!(axtask::SINGLE_CPU && !axhal::asm::irqs_enabled());
    use core::sync::atomic::Ordering;
    let outer = &thread.file_table;
    if outer.writer_count() != 0 { return None; }
    core::sync::atomic::compiler_fence(Ordering::Acquire);
    let inner = unsafe { &*outer.as_mut_ptr() };
    if inner.writer_count() != 0 { return None; }
    core::sync::atomic::compiler_fence(Ordering::Acquire);
    Some(op(unsafe { &*inner.as_mut_ptr() }))
}

/// # Safety
/// Only at a fresh syscall boundary with no outstanding descriptor borrows.
/// The operation must not block, schedule, reenter the table or enable IRQs.
#[inline]
pub(crate) unsafe fn with_local_files_mut<T>(
    thread: &crate::task::Thread, _guard: &kernel_guard::NoPreemptIrqSave,
    op: impl FnOnce(&mut FileTable) -> T,
) -> T {
    debug_assert!(axtask::SINGLE_CPU && !axhal::asm::irqs_enabled());
    use core::sync::atomic::{compiler_fence, Ordering};
    // Both NoPreemptRwLocks use preemption exclusion alone on UP. The
    // enclosing guard already provides it for the entire operation.
    compiler_fence(Ordering::Acquire);
    let handle = unsafe { &*thread.file_table.as_mut_ptr() };
    let result = op(unsafe { &mut *handle.as_mut_ptr() });
    compiler_fence(Ordering::Release);
    result
}

/// # Safety
/// Call at syscall entry on the current thread with no active table borrows.
#[inline]
pub(crate) unsafe fn try_close_irq_off(
    thread: &crate::task::Thread, fd: i32, guard: &kernel_guard::NoPreemptIrqSave,
    release: Option<&mut Option<FileDescriptor>>,
) -> Option<AxResult<isize>> {
    if !axtask::SINGLE_CPU { return None; }
    // SAFETY: synchronous close at syscall entry. Only inspect the entry
    // and detach it here. Release the object outside the table borrow.
    let removed = unsafe {
        with_local_files_mut(thread, guard, |inner| {
            let Some(entry) = inner.get(fd as usize) else { return Some(None) };
            match &entry.inner {
                DescriptorFile::Ephemeral(file) if file.can_close_local() => {}
                // A low slot never shrinks the vector or scans trailing holes.
                // Only the outer syscall loop can release a full file with
                // IRQs enabled, after this exclusive borrow ends.
                DescriptorFile::Fs(_) if fd < 16 && release.as_ref().is_some_and(|s| s.is_none()) => {}
                _ => return None,
            }
            Some(inner.remove(fd as usize))
        })
    }?;
    if removed.is_none() { return Some(Err(AxError::BadFileDescriptor)); }
    if let Some(FileDescriptor { inner: DescriptorFile::Ephemeral(file), .. }) = removed {
        file.drop_irq_off();
    } else if let Some(out) = release {
        *out = removed;
    } else {
        unreachable!("only ephemeral closes can complete without a release slot");
    }
    Some(Ok(0))
}

pub fn current_files() -> SharedFileTable {
    current().as_thread().file_table.read().clone()
}

/// Get a file-like object by `fd`.
pub fn get_file_like(fd: c_int) -> AxResult<Arc<dyn FileLike>> {
    Ok(get_descriptor(fd)?.into_file())
}

pub(crate) fn get_descriptor(fd: c_int) -> AxResult<DescriptorFile> {
    if axtask::SINGLE_CPU {
        let _guard = kernel_guard::NoPreemptIrqSave::new();
        // SAFETY: UP with interrupts and preemption disabled. Pinning only
        // acquires a reference. Promotion happens after leaving the guard.
        if let Some(file) = unsafe { local_descriptor(fd, DescriptorFile::pin) } {
            return Ok(file);
        }
    }
    current()
        .as_thread()
        .file_table
        .read()
        .read()
        .get(fd as usize)
        .map(|fd| fd.inner.pin())
        .ok_or(AxError::BadFileDescriptor)
}

// Private tables need only the handle guard. A fork with CLONE_FILES, or a
// concurrent observer holding the Arc, uses the shared table's own writer.
fn with_current_table_mut<R>(f: impl FnOnce(&mut FileTable) -> R) -> R {
    let curr = current();
    let mut handle = curr.as_thread().file_table.write();
    if let Some(private) = Arc::get_mut(&mut *handle) {
        return f(private.get_mut());
    }
    if let Some(mut table) = handle.try_write() {
        return f(&mut table);
    }
    let shared = handle.clone();
    drop(handle);
    f(&mut shared.write())
}

/// Add a file to the file descriptor table.
pub fn add_file_like(f: Arc<dyn FileLike>, cloexec: bool) -> AxResult<c_int> {
    let inner = match f.downcast_arc::<Pipe>() {
        Ok(pipe) => DescriptorFile::Pipe(pipe::PipeDescriptor::new(pipe)),
        Err(file) => DescriptorFile::Other(file),
    };
    add_descriptor(inner, cloexec)
}

pub(crate) fn add_descriptor(inner: DescriptorFile, cloexec: bool) -> AxResult<c_int> {
    let curr = current();
    let limit = curr.as_thread().proc_data.rlim.read()[RLIMIT_NOFILE].current;
    let mut descriptor = Some(FileDescriptor { inner, cloexec });
    if axtask::SINGLE_CPU
        && let Some(handle) = curr.as_thread().file_table.try_write()
        && let Some(mut table) = handle.try_write()
        && let Some(fd) = table.try_install_next(limit as usize, &mut descriptor)
    {
        return Ok(fd as c_int);
    }
    with_current_table_mut(|table| {
        table
            .add_with(0, limit as usize, || descriptor.take().unwrap())
            .map(|fd| fd as c_int)
    })
}

/// Close a file by `fd`.
pub fn close_file_like(fd: c_int) -> AxResult {
    // The last file reference may flush or wake a task. Drop it after both guards.
    let file = with_current_table_mut(|table| table.remove(fd as usize))
        .ok_or(AxError::BadFileDescriptor)?;
    drop(file);
    debug!("close_file_like <= fd: {fd}");
    Ok(())
}

pub fn add_stdio(fd_table: &mut FileTable) -> AxResult<()> {
    assert_eq!(fd_table.count(), 0);
    let cx = FS_CONTEXT.lock();
    let open = |options: &mut OpenOptions| {
        AxResult::Ok(Arc::new(File::new(
            options.open(&cx, "/dev/console")?.into_file()?,
        )))
    };

    let tty_in = open(OpenOptions::new().read(true).write(false))?;
    let tty_out = open(OpenOptions::new().read(false).write(true))?;
    fd_table
        .add(FileDescriptor {
            inner: DescriptorFile::Other(tty_in),
            cloexec: false,
        })
        .map_err(|_| AxError::TooManyOpenFiles)?;
    fd_table
        .add(FileDescriptor {
            inner: DescriptorFile::Other(tty_out.clone()),
            cloexec: false,
        })
        .map_err(|_| AxError::TooManyOpenFiles)?;
    fd_table
        .add(FileDescriptor {
            inner: DescriptorFile::Other(tty_out),
            cloexec: false,
        })
        .map_err(|_| AxError::TooManyOpenFiles)?;

    Ok(())
}
