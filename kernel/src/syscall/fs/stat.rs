use core::ffi::{c_char, c_int};

use axerrno::{AxError, AxResult};
use axfs::FS_CONTEXT;
use axfs_ng_vfs::Location;
use axtask::current;
use linux_raw_sys::general::{
    __kernel_fsid_t, AT_EMPTY_PATH, R_OK, W_OK, X_OK, stat, statfs, statx,
};
use starry_vm::{VmMutPtr, VmPtr};

use super::permission::AccessIdentity;
use crate::{
    file::{File, FileLike, Kstat, get_file_like, metadata_to_kstat},
    mm::vm_load_string,
    task::AsThread,
};

fn load_stat_path(path: *const c_char, flags: u32) -> AxResult<Option<alloc::string::String>> {
    let Some(ptr) = path.nullable() else {
        return if flags & AT_EMPTY_PATH != 0 {
            Ok(None)
        } else {
            Err(AxError::BadAddress)
        };
    };
    // libc implements fstat with an empty pathname on some ABIs.
    if flags & AT_EMPTY_PATH != 0 && ptr.vm_read()? == 0 {
        return Ok(None);
    }
    vm_load_string(ptr).map(Some)
}

fn stat_at(dirfd: i32, path: Option<alloc::string::String>, flags: u32) -> AxResult<Kstat> {
    use linux_raw_sys::general::{AT_FDCWD, AT_SYMLINK_NOFOLLOW};
    if let Some(path) = path {
        let cred = current().as_thread().credentials.read().clone();
        let loc = AccessIdentity::new(&cred, true).lookup_at(
            dirfd,
            path,
            flags & AT_SYMLINK_NOFOLLOW == 0,
        )?;
        Ok(metadata_to_kstat(&loc.metadata()?))
    } else if dirfd == AT_FDCWD {
        Ok(metadata_to_kstat(
            &FS_CONTEXT.lock().current_dir().metadata()?,
        ))
    } else {
        get_file_like(dirfd)?.stat()
    }
}

/// Get the file metadata by `path` and write into `statbuf`.
///
/// Return 0 if success.
#[cfg(target_arch = "x86_64")]
pub fn sys_stat(path: *const c_char, statbuf: *mut stat) -> AxResult<isize> {
    use linux_raw_sys::general::AT_FDCWD;

    sys_fstatat(AT_FDCWD, path, statbuf, 0)
}

/// Get file metadata by `fd` and write into `statbuf`.
///
/// Return 0 if success.
pub fn sys_fstat(fd: i32, statbuf: *mut stat) -> AxResult<isize> {
    // Metadata is available for every descriptor, including O_PATH handles.
    // Avoid converting it back into a pathname/backend and cloning it twice.
    statbuf.vm_write(get_file_like(fd)?.stat()?.into())?;
    Ok(0)
}

/// Get the metadata of the symbolic link and write into `buf`.
///
/// Return 0 if success.
#[cfg(target_arch = "x86_64")]
pub fn sys_lstat(path: *const c_char, statbuf: *mut stat) -> AxResult<isize> {
    use linux_raw_sys::general::{AT_FDCWD, AT_SYMLINK_NOFOLLOW};

    sys_fstatat(AT_FDCWD, path, statbuf, AT_SYMLINK_NOFOLLOW)
}

pub fn sys_fstatat(
    dirfd: i32,
    path: *const c_char,
    statbuf: *mut stat,
    flags: u32,
) -> AxResult<isize> {
    use linux_raw_sys::general::{AT_NO_AUTOMOUNT, AT_SYMLINK_NOFOLLOW};
    if flags & !(AT_EMPTY_PATH | AT_NO_AUTOMOUNT | AT_SYMLINK_NOFOLLOW) != 0 {
        return Err(AxError::InvalidInput);
    }
    let path = load_stat_path(path, flags)?;

    debug!("sys_fstatat <= dirfd: {dirfd}, path: {path:?}, flags: {flags}");

    statbuf.vm_write(stat_at(dirfd, path, flags)?.into())?;
    Ok(0)
}

pub fn sys_statx(
    dirfd: c_int,
    path: *const c_char,
    flags: u32,
    mask: u32,
    statxbuf: *mut statx,
) -> AxResult<isize> {
    // `statx()` uses pathname, dirfd, and flags to identify the target
    // file in one of the following ways:

    // An absolute pathname(situation 1)
    //        If pathname begins with a slash, then it is an absolute
    //        pathname that identifies the target file.  In this case,
    //        dirfd is ignored.

    // A relative pathname(situation 2)
    //        If pathname is a string that begins with a character other
    //        than a slash and dirfd is AT_FDCWD, then pathname is a
    //        relative pathname that is interpreted relative to the
    //        process's current working directory.

    // A directory-relative pathname(situation 3)
    //        If pathname is a string that begins with a character other
    //        than a slash and dirfd is a file descriptor that refers to
    //        a directory, then pathname is a relative pathname that is
    //        interpreted relative to the directory referred to by dirfd.
    //        (See openat(2) for an explanation of why this is useful.)

    // By file descriptor(situation 4)
    //        If pathname is an empty string (or NULL since Linux 6.11)
    //        and the AT_EMPTY_PATH flag is specified in flags (see
    //        below), then the target file is the one referred to by the
    //        file descriptor dirfd.

    use linux_raw_sys::general::{
        AT_NO_AUTOMOUNT, AT_STATX_SYNC_TYPE, AT_SYMLINK_NOFOLLOW, STATX__RESERVED,
    };
    if flags & !(AT_EMPTY_PATH | AT_NO_AUTOMOUNT | AT_STATX_SYNC_TYPE | AT_SYMLINK_NOFOLLOW) != 0
        || flags & AT_STATX_SYNC_TYPE == AT_STATX_SYNC_TYPE
        || mask & STATX__RESERVED != 0
    {
        return Err(AxError::InvalidInput);
    }
    let path = load_stat_path(path, flags)?;
    debug!("sys_statx <= dirfd: {dirfd}, path: {path:?}, flags: {flags}");

    let metadata = stat_at(dirfd, path, flags)?;
    statxbuf.vm_write(metadata.into())?;

    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_access(path: *const c_char, mode: u32) -> AxResult<isize> {
    use linux_raw_sys::general::AT_FDCWD;

    sys_faccessat2(AT_FDCWD, path, mode, 0)
}

pub fn sys_faccessat2(dirfd: c_int, path: *const c_char, mode: u32, flags: u32) -> AxResult<isize> {
    use linux_raw_sys::general::{AT_EACCESS, AT_FDCWD, AT_SYMLINK_NOFOLLOW, S_IFDIR, S_IFMT};
    if mode & !(R_OK | W_OK | X_OK) != 0
        || flags & !(AT_EMPTY_PATH | AT_EACCESS | AT_SYMLINK_NOFOLLOW) != 0
    {
        return Err(AxError::InvalidInput);
    }
    let cred = current().as_thread().credentials.read().clone();
    let who = AccessIdentity::new(&cred, flags & AT_EACCESS != 0);
    let path = vm_load_string(path)?;
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Err(AxError::NotFound);
        }
        if dirfd == AT_FDCWD {
            who.check_location(FS_CONTEXT.lock().current_dir(), mode)?;
        } else {
            let stat = get_file_like(dirfd)?.stat()?;
            who.check(
                stat.uid,
                stat.gid,
                stat.mode,
                stat.mode & S_IFMT == S_IFDIR,
                mode,
            )?;
        }
    } else {
        let base = if path.starts_with('/') {
            AT_FDCWD
        } else {
            dirfd
        };
        let loc = crate::file::with_fs(base, |fs| {
            who.lookup(
                fs,
                &path,
                flags & AT_SYMLINK_NOFOLLOW == 0,
                Location::lookup_no_follow,
            )
        })?;
        who.check_location(&loc, mode)?;
    }
    Ok(0)
}

fn statfs(loc: &Location) -> AxResult<statfs> {
    let stat = loc.filesystem().stat()?;
    // FIXME: Zeroable
    let mut result: statfs = unsafe { core::mem::zeroed() };
    result.f_type = stat.fs_type as _;
    result.f_bsize = stat.block_size as _;
    result.f_blocks = stat.blocks as _;
    result.f_bfree = stat.blocks_free as _;
    result.f_bavail = stat.blocks_available as _;
    result.f_files = stat.file_count as _;
    result.f_ffree = stat.free_file_count as _;
    // TODO: fsid
    result.f_fsid = __kernel_fsid_t {
        val: [0, loc.mountpoint().device() as _],
    };
    result.f_namelen = stat.name_length as _;
    result.f_frsize = stat.fragment_size as _;
    result.f_flags = stat.mount_flags as _;
    Ok(result)
}

pub fn sys_statfs(path: *const c_char, buf: *mut statfs) -> AxResult<isize> {
    let path = vm_load_string(path)?;
    debug!("sys_statfs <= path: {path:?}");

    buf.vm_write(statfs(
        &FS_CONTEXT
            .lock()
            .resolve(path)?
            .mountpoint()
            .root_location(),
    )?)?;
    Ok(0)
}

pub fn sys_fstatfs(fd: i32, buf: *mut statfs) -> AxResult<isize> {
    debug!("sys_fstatfs <= fd: {fd}");

    buf.vm_write(statfs(File::from_fd(fd)?.inner().location())?)?;
    Ok(0)
}
