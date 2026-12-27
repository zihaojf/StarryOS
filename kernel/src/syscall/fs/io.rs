use alloc::{borrow::Cow, sync::Arc, vec};
use core::{
    ffi::{c_char, c_int},
    task::Context,
};

use axerrno::{AxError, AxResult, LinuxError};
use axfs::{FileFlags, OpenOptions};
use axio::{Seek, SeekFrom};
use axpoll::{IoEvents, Pollable};
use axtask::current;
use linux_raw_sys::general::{__kernel_off_t, AT_FDCWD, RWF_HIPRI, W_OK};
use starry_vm::{VmMutPtr, VmPtr};
use syscalls::Sysno;

use super::permission::AccessIdentity;
use crate::{
    file::{Directory, File, FileLike, Pipe, Socket, get_file_like},
    mm::{IoVec, IoVectorBuf, VmBytes, VmBytesMut},
    task::AsThread,
};

struct DummyFd;
impl FileLike for DummyFd {
    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[dummy]".into()
    }
}
impl Pollable for DummyFd {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    fn register(&self, _context: &mut Context<'_>, _events: IoEvents) {}
}

pub fn sys_dummy_fd(sysno: Sysno) -> AxResult<isize> {
    if current().name().starts_with("qemu-") {
        // We need to be honest to qemu, since it can automatically fallback to
        // other strategies.
        return Err(AxError::Unsupported);
    }
    warn!("Dummy fd created: {sysno}");
    DummyFd.add_to_fd_table(false).map(|fd| fd as isize)
}

// Use the existing pinned descriptor across a failed resident copy. A
// retry may resolve user faults only after dropping all direct-I/O guards.
fn memory_io(file: &dyn FileLike, write: bool, vecs: &[IoVec]) -> Option<isize> {
    memory_io_at(file.downcast_ref::<File>()?, write, vecs, None)
}

fn memory_io_at(file: &File, write: bool, vecs: &[IoVec], at: Option<u64>) -> Option<isize> {
    if !file.direct_memory() { return None; }
    let len = vecs.iter().try_fold(0usize, |n, v| n.checked_add(v.iov_len.try_into().ok()?))?;
    let result = file.inner().try_memory_io(write, len, at, |mut skip, mut bytes| {
        for v in vecs {
            let size = v.iov_len as usize;
            if skip >= size { skip -= size; continue; }
            let ptr = v.iov_base.wrapping_add(skip);
            let n = bytes.len().min(size - skip);
            let copied = if write {
                crate::mm::try_read_resident(ptr, &mut bytes[..n])
            } else {
                crate::mm::try_write_resident(ptr, &bytes[..n])
            };
            if !copied { return false; }
            bytes = &mut bytes[n..];
            if bytes.is_empty() { break; }
            skip = 0;
        }
        bytes.is_empty()
    })?;
    crate::profile::memory_io();
    Some(result as isize)
}

/// Read data from the file indicated by `fd`.
///
/// Return the read size if success.
#[inline]
pub(crate) fn sys_read(
    fd: i32, buf: *mut u8, len: usize,
) -> core::ops::ControlFlow<axtask::UserWait<alloc::sync::Arc<Pipe>>, AxResult<isize>> {
    debug!("sys_read <= fd: {fd}, buf: {buf:p}, len: {len}");
    if (1..=8).contains(&len) {
        let result = Pipe::begin_short_read(fd, buf, len)?;
        return core::ops::ControlFlow::Continue(result.map(|n| n as isize));
    }
    core::ops::ControlFlow::Continue(read_file(fd, buf, len))
}

#[inline(never)]
fn read_file(fd: i32, buf: *mut u8, len: usize) -> AxResult<isize> {
    let pinned = crate::file::get_descriptor(fd)?;
    if let crate::file::DescriptorFile::Pipe(pipe) = &pinned {
        return if len >= memory_addr::PAGE_SIZE_4K {
            pipe.read_user(buf, len).map(|n| n as isize)
        } else {
            pipe.read(&mut VmBytesMut::new(buf, len)).map(|n| n as isize)
        };
    }
    // Descriptors installed via an untyped file handle can still be pipes.
    let file = pinned.into_file();
    if let Some(n) = memory_io(&*file, false, &[IoVec { iov_base: buf, iov_len: len as _ }]) {
        return Ok(n);
    }
    if len >= 4096
        && let Some(pipe) = file.downcast_ref::<crate::file::Pipe>()
    {
        return Ok(pipe.read_user(buf, len)? as _);
    }
    Ok(file.read(&mut VmBytesMut::new(buf, len))? as _)
}

pub fn sys_readv(fd: i32, iov: *const IoVec, iovcnt: usize) -> AxResult<isize> {
    debug!("sys_readv <= fd: {fd}, iovcnt: {iovcnt}");
    let f = get_file_like(fd)?;
    if iovcnt == 1 {
        let vec = iov.vm_read()?;
        if vec.iov_len < 0 {
            return Err(AxError::InvalidInput);
        }
        if let Some(n) = memory_io(&*f, false, &[vec]) { return Ok(n); }
        return f
            .read(&mut VmBytesMut::new(vec.iov_base, vec.iov_len as usize))
            .map(|n| n as _);
    }
    let buf = IoVectorBuf::new(iov, iovcnt)?;
    if let Some(vecs) = buf.inline_vecs()
        && let Some(n) = memory_io(&*f, false, vecs)
    {
        return Ok(n);
    }
    f.read(&mut buf.into_io())
        .map(|n| n as _)
}

/// Write data to the file indicated by `fd`.
///
/// Return the written size if success.
#[inline]
pub fn sys_write(fd: i32, buf: *mut u8, len: usize) -> AxResult<isize> {
    debug!("sys_write <= fd: {fd}, buf: {buf:p}, len: {len}");
    if (1..=8).contains(&len) {
        return Pipe::write_short_fd(fd, buf, len).map(|n| n as _);
    }
    write_file(fd, buf, len)
}

#[inline(never)]
fn write_file(fd: i32, buf: *mut u8, len: usize) -> AxResult<isize> {
    let fd = crate::file::get_descriptor(fd)?;
    if let crate::file::DescriptorFile::Other(file) = &fd
        && let Some(n) = memory_io(&**file, true, &[IoVec { iov_base: buf, iov_len: len as _ }])
    {
        return Ok(n);
    }
    Ok(fd.write(VmBytes::new(buf, len))? as _)
}

pub fn sys_writev(fd: i32, iov: *const IoVec, iovcnt: usize) -> AxResult<isize> {
    debug!("sys_writev <= fd: {fd}, iovcnt: {iovcnt}");
    let f = get_file_like(fd)?;
    if iovcnt == 1 {
        let vec = iov.vm_read()?;
        if vec.iov_len < 0 {
            return Err(AxError::InvalidInput);
        }
        if let Some(n) = memory_io(&*f, true, &[vec]) { return Ok(n); }
        return f
            .write(&mut VmBytes::new(vec.iov_base, vec.iov_len as usize))
            .map(|n| n as _);
    }
    let buf = IoVectorBuf::new(iov, iovcnt)?;
    if let Some(vecs) = buf.inline_vecs()
        && let Some(n) = memory_io(&*f, true, vecs)
    {
        return Ok(n);
    }
    f.write(&mut buf.into_io())
        .map(|n| n as _)
}

pub fn sys_lseek(fd: c_int, offset: __kernel_off_t, whence: c_int) -> AxResult<isize> {
    debug!("sys_lseek <= {fd} {offset} {whence}");
    let pos = match whence {
        0 => SeekFrom::Start(offset as _),
        1 => SeekFrom::Current(offset as _),
        2 => SeekFrom::End(offset as _),
        _ => return Err(AxError::InvalidInput),
    };
    let off = positional_file(fd)?.inner().seek(pos)?;
    Ok(off as _)
}

pub fn sys_truncate(path: *const c_char, length: __kernel_off_t) -> AxResult<isize> {
    crate::mm::with_vm_path(path, |path| {
        debug!("sys_truncate <= {path:?} {length}");
        if length < 0 {
            return Err(AxError::InvalidInput);
        }
        let cred = current().as_thread().credentials.read().clone();
        let who = AccessIdentity::new(&cred, true);
        let loc = who.lookup_at(AT_FDCWD, path, true)?;
        if loc.is_dir() {
            return Err(AxError::IsADirectory);
        }
        who.check_location(&loc, W_OK)?;
        let file = OpenOptions::new().write(true).open_loc(loc)?.into_file()?;
        file.access(FileFlags::WRITE)?.set_len(length as _)?;
        Ok(0)
    })
}

pub fn sys_ftruncate(fd: c_int, length: __kernel_off_t) -> AxResult<isize> {
    debug!("sys_ftruncate <= {fd} {length}");
    let f = File::from_fd(fd)?;
    f.inner().access(FileFlags::WRITE)?.set_len(length as _)?;
    Ok(0)
}

pub fn sys_fallocate(
    fd: c_int,
    mode: u32,
    offset: __kernel_off_t,
    len: __kernel_off_t,
) -> AxResult<isize> {
    debug!("sys_fallocate <= fd: {fd}, mode: {mode}, offset: {offset}, len: {len}");
    if mode != 0 {
        return Err(AxError::InvalidInput);
    }
    let f = File::from_fd(fd)?;
    let inner = f.inner();
    let file = inner.access(FileFlags::WRITE)?;
    file.set_len(file.location().len()?.max(offset as u64 + len as u64))?;
    Ok(0)
}

fn sync_fd(fd: c_int, data_only: bool) -> AxResult<isize> {
    let node = get_file_like(fd)?;
    match node.downcast_arc::<File>() {
        Ok(file) => file.inner().sync(data_only)?,
        Err(other) => other.downcast_arc::<Directory>().map_err(|_| AxError::InvalidInput)?
            .inner().filesystem().flush()?,
    }
    Ok(0)
}

pub fn sys_fsync(fd: c_int) -> AxResult<isize> {
    debug!("sys_fsync <= {fd}");
    sync_fd(fd, false)
}

pub fn sys_fdatasync(fd: c_int) -> AxResult<isize> {
    debug!("sys_fdatasync <= {fd}");
    sync_fd(fd, true)
}

pub fn sys_fadvise64(
    fd: c_int,
    offset: __kernel_off_t,
    len: __kernel_off_t,
    advice: u32,
) -> AxResult<isize> {
    debug!("sys_fadvise64 <= fd: {fd}, offset: {offset}, len: {len}, advice: {advice}");
    if Pipe::from_fd(fd).is_ok() {
        return Err(AxError::BrokenPipe);
    }
    if advice > 5 {
        return Err(AxError::InvalidInput);
    }
    Ok(0)
}

// A stream may be readable or writable while having no seek position.
fn positional_file(fd: c_int) -> AxResult<Arc<File>> {
    File::from_fd(fd).map_err(|e| {
        if e == AxError::BrokenPipe {
            LinuxError::ESPIPE.into()
        } else {
            e
        }
    })
}

fn positioned_write(
    file: &File,
    src: impl axio::Read + axio::IoBuf,
    offset: i64,
) -> AxResult<usize> {
    let inner = file.inner();
    if inner.flags().contains(FileFlags::APPEND) {
        inner.access(FileFlags::WRITE)?.append(src).map(|(n, _)| n)
    } else {
        inner.write_at(src, offset as u64)
    }
}

pub fn sys_pread64(fd: c_int, buf: *mut u8, len: usize, offset: __kernel_off_t) -> AxResult<isize> {
    let f = positional_file(fd)?;
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    let vec = IoVec { iov_base: buf, iov_len: len as _ };
    if let Some(n) = memory_io_at(&f, false, &[vec], Some(offset as u64)) {
        return Ok(n);
    }
    let read = f.inner().read_at(VmBytesMut::new(buf, len), offset as _)?;
    Ok(read as _)
}

pub fn sys_pwrite64(
    fd: c_int,
    buf: *const u8,
    len: usize,
    offset: __kernel_off_t,
) -> AxResult<isize> {
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    let file = positional_file(fd)?;
    let vec = IoVec { iov_base: buf.cast_mut(), iov_len: len as _ };
    if let Some(n) = memory_io_at(&file, true, &[vec], Some(offset as u64)) {
        return Ok(n);
    }
    let write = positioned_write(&file, VmBytes::new(buf, len), offset)?;
    Ok(write as _)
}

pub fn sys_preadv(
    fd: c_int,
    iov: *const IoVec,
    iovcnt: usize,
    offset: __kernel_off_t,
) -> AxResult<isize> {
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    let file = positional_file(fd)?;
    let buf = IoVectorBuf::new(iov, iovcnt)?;
    if let Some(vecs) = buf.inline_vecs()
        && let Some(n) = memory_io_at(&file, false, vecs, Some(offset as u64))
    {
        return Ok(n);
    }
    file.inner()
        .read_at(buf.into_io(), offset as u64)
        .map(|n| n as _)
}

pub fn sys_pwritev(
    fd: c_int,
    iov: *const IoVec,
    iovcnt: usize,
    offset: __kernel_off_t,
) -> AxResult<isize> {
    if offset < 0 {
        return Err(AxError::InvalidInput);
    }
    let file = positional_file(fd)?;
    let buf = IoVectorBuf::new(iov, iovcnt)?;
    if let Some(vecs) = buf.inline_vecs()
        && let Some(n) = memory_io_at(&file, true, vecs, Some(offset as u64))
    {
        return Ok(n);
    }
    positioned_write(&file, buf.into_io(), offset).map(|n| n as _)
}

pub fn sys_preadv2(
    fd: c_int,
    iov: *const IoVec,
    iovcnt: usize,
    offset: __kernel_off_t,
    flags: u32,
) -> AxResult<isize> {
    if flags & !RWF_HIPRI != 0 {
        return Err(LinuxError::EOPNOTSUPP.into());
    }
    if offset == -1 {
        sys_readv(fd, iov, iovcnt)
    } else {
        sys_preadv(fd, iov, iovcnt, offset)
    }
}

pub fn sys_pwritev2(
    fd: c_int,
    iov: *const IoVec,
    iovcnt: usize,
    offset: __kernel_off_t,
    flags: u32,
) -> AxResult<isize> {
    if flags & !RWF_HIPRI != 0 {
        return Err(LinuxError::EOPNOTSUPP.into());
    }
    if offset == -1 {
        sys_writev(fd, iov, iovcnt)
    } else {
        sys_pwritev(fd, iov, iovcnt, offset)
    }
}

enum SendFile {
    Direct(Arc<dyn FileLike>),
    Offset(Arc<File>, *mut u64),
}

impl SendFile {
    fn has_data(&self) -> bool {
        match self {
            SendFile::Direct(file) => file.poll(),
            SendFile::Offset(file, ..) => file.poll(),
        }
        .contains(IoEvents::IN)
    }

    fn read(&mut self, mut buf: &mut [u8]) -> AxResult<usize> {
        match self {
            SendFile::Direct(file) => file.read(&mut buf),
            SendFile::Offset(file, offset) => {
                let off = offset.vm_read()?;
                let bytes_read = file.inner().read_at(&mut buf, off)?;
                offset.vm_write(off + bytes_read as u64)?;
                Ok(bytes_read)
            }
        }
    }

    fn write(&mut self, mut buf: &[u8]) -> AxResult<usize> {
        match self {
            SendFile::Direct(file) => file.write(&mut buf),
            SendFile::Offset(file, offset) => {
                let off = offset.vm_read()?;
                let bytes_written = file.inner().write_at(buf, off)?;
                offset.vm_write(off + bytes_written as u64)?;
                Ok(bytes_written)
            }
        }
    }
}

fn do_send(mut src: SendFile, mut dst: SendFile, len: usize) -> AxResult<usize> {
    let mut buf = vec![0; 0x1000];
    let mut total_written = 0;
    let mut remaining = len;

    while remaining > 0 {
        if total_written > 0 && !src.has_data() {
            break;
        }
        let to_read = buf.len().min(remaining);
        let bytes_read = match src.read(&mut buf[..to_read]) {
            Ok(n) => n,
            Err(AxError::WouldBlock) if total_written > 0 => break,
            Err(e) => return Err(e),
        };
        if bytes_read == 0 {
            break;
        }

        let bytes_written = dst.write(&buf[..bytes_read])?;
        if bytes_written < bytes_read {
            break;
        }

        total_written += bytes_written;
        remaining -= bytes_written;
    }

    Ok(total_written)
}

pub fn sys_sendfile(out_fd: c_int, in_fd: c_int, offset: *mut u64, len: usize) -> AxResult<isize> {
    debug!(
        "sys_sendfile <= out_fd: {}, in_fd: {}, offset: {}, len: {}",
        out_fd,
        in_fd,
        !offset.is_null(),
        len
    );

    let src = if !offset.is_null() {
        if offset.vm_read()? > u32::MAX as u64 {
            return Err(AxError::InvalidInput);
        }
        SendFile::Offset(File::from_fd(in_fd)?, offset)
    } else {
        SendFile::Direct(get_file_like(in_fd)?)
    };

    let dst = SendFile::Direct(get_file_like(out_fd)?);

    do_send(src, dst, len).map(|n| n as _)
}

pub fn sys_copy_file_range(
    fd_in: c_int,
    off_in: *mut u64,
    fd_out: c_int,
    off_out: *mut u64,
    len: usize,
    _flags: u32,
) -> AxResult<isize> {
    debug!(
        "sys_copy_file_range <= fd_in: {}, off_in: {}, fd_out: {}, off_out: {}, len: {}, flags: {}",
        fd_in,
        !off_in.is_null(),
        fd_out,
        !off_out.is_null(),
        len,
        _flags
    );

    // TODO: check flags
    // TODO: check both regular files
    // TODO: check same file and overlap

    let src = if !off_in.is_null() {
        SendFile::Offset(File::from_fd(fd_in)?, off_in)
    } else {
        SendFile::Direct(get_file_like(fd_in)?)
    };

    let dst = if !off_out.is_null() {
        SendFile::Offset(File::from_fd(fd_out)?, off_out)
    } else {
        SendFile::Direct(get_file_like(fd_out)?)
    };

    do_send(src, dst, len).map(|n| n as _)
}

pub fn sys_splice(
    fd_in: c_int,
    off_in: *mut i64,
    fd_out: c_int,
    off_out: *mut i64,
    len: usize,
    _flags: u32,
) -> AxResult<isize> {
    debug!(
        "sys_splice <= fd_in: {}, off_in: {}, fd_out: {}, off_out: {}, len: {}, flags: {}",
        fd_in,
        !off_in.is_null(),
        fd_out,
        !off_out.is_null(),
        len,
        _flags
    );

    let mut has_pipe = false;

    if DummyFd::from_fd(fd_in).is_ok() || DummyFd::from_fd(fd_out).is_ok() {
        return Err(AxError::BadFileDescriptor);
    }

    let src = if !off_in.is_null() {
        if Pipe::from_fd(fd_in).is_ok() {
            return Err(LinuxError::ESPIPE.into());
        }
        if off_in.vm_read()? < 0 {
            return Err(AxError::InvalidInput);
        }
        SendFile::Offset(File::from_fd(fd_in)?, off_in.cast())
    } else {
        if let Ok(src) = Pipe::from_fd(fd_in) {
            if !src.is_read() {
                return Err(AxError::BadFileDescriptor);
            }
            has_pipe = true;
        }
        if let Ok(file) = File::from_fd(fd_in)
            && file.inner().is_path()
        {
            return Err(AxError::InvalidInput);
        }
        SendFile::Direct(get_file_like(fd_in)?)
    };

    let dst = if !off_out.is_null() {
        if Pipe::from_fd(fd_out).is_ok() {
            return Err(LinuxError::ESPIPE.into());
        }
        if off_out.vm_read()? < 0 {
            return Err(AxError::InvalidInput);
        }
        SendFile::Offset(File::from_fd(fd_out)?, off_out.cast())
    } else {
        if let Ok(dst) = Pipe::from_fd(fd_out) {
            if !dst.is_write() {
                return Err(AxError::BadFileDescriptor);
            }
            has_pipe = true;
        }
        if let Ok(file) = File::from_fd(fd_out)
            && file.inner().access(FileFlags::APPEND).is_ok()
        {
            return Err(AxError::InvalidInput);
        }
        let dst = get_file_like(fd_out)?;
        if let Some(file) = dst.downcast_ref::<File>() {
            file.inner().access(FileFlags::WRITE)?;
        } else if dst.is::<Directory>() {
            return Err(AxError::BadFileDescriptor);
        } else if !dst.is::<Pipe>() && !dst.is::<Socket>() {
            return Err(AxError::InvalidInput);
        }
        SendFile::Direct(dst)
    };

    if !has_pipe {
        return Err(AxError::InvalidInput);
    }
    // Directories have no splice read operation.
    if matches!(&src, SendFile::Direct(fd) if fd.is::<Directory>()) {
        return Err(AxError::InvalidInput);
    }

    // Linux's AF_UNIX stream splice reader reports EINVAL before connection.
    let unix_source = matches!(&src, SendFile::Direct(fd) if fd.downcast_ref::<Socket>()
        .is_some_and(|socket| matches!(&socket.0, axnet::Socket::Unix(_))));
    match do_send(src, dst, len) {
        Err(AxError::NotConnected) if unix_source => Err(AxError::InvalidInput),
        result => result.map(|n| n as _),
    }
}
