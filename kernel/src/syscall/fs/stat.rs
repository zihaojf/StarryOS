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
    mm::with_vm_path,
    task::AsThread,
};

/// Snapshot a resident `stat` or `statx` image for fast-trap bursts.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline]
pub(crate) unsafe fn snapshot_fstat_irq_off(
    fd: i32,
    extended: bool,
    out: &mut [u8; core::mem::size_of::<statx>()],
) -> Option<usize> {
    if !axtask::SINGLE_CPU || fd < 0 {
        return None;
    }
    let snapshot = unsafe {
        crate::file::local_descriptor(fd, |entry| {
            let metadata = entry.as_file()?.inner().try_metadata()?;
            Some(metadata_to_kstat(&metadata))
        })
    }??;
    if extended {
        let value = statx::from(snapshot);
        let len = core::mem::size_of::<statx>();
        let bytes = unsafe {
            core::slice::from_raw_parts(core::ptr::from_ref(&value).cast::<u8>(), len)
        };
        out[..len].copy_from_slice(bytes);
        Some(len)
    } else {
        let value = stat::from(snapshot);
        let len = core::mem::size_of::<stat>();
        let bytes = unsafe {
            core::slice::from_raw_parts(core::ptr::from_ref(&value).cast::<u8>(), len)
        };
        out[..len].copy_from_slice(bytes);
        Some(len)
    }
}

/// Write a pre-snapshotted `stat`/`statx` image to user memory for `fstat`/`statx`/`fstatat`.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub(crate) fn try_write_cached_fstat(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    cached_fd: i32,
    cached_bytes: &[u8],
    guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<AxResult<isize>> {
    use linux_raw_sys::general::{AT_NO_AUTOMOUNT, AT_SYMLINK_NOFOLLOW, STATX__RESERVED};
    use memory_addr::PAGE_SIZE_4K;
    use syscalls::Sysno;

    if a0 as i32 != cached_fd {
        return None;
    }
    let extended = nr == Sysno::statx as usize;
    // On RV64 and LA64 the two ABIs have distinct lengths. A format
    // change must retry with a fresh snapshot, even for the same fd.
    const { assert!(core::mem::size_of::<stat>() != core::mem::size_of::<statx>()) };
    let len = if extended { core::mem::size_of::<statx>() } else { core::mem::size_of::<stat>() };
    if cached_bytes.len() != len {
        return None;
    }
    let dst = if nr == Sysno::fstat as usize {
        a1
    } else {
        #[cfg(target_arch = "riscv64")]
        let at = Sysno::newfstatat;
        #[cfg(target_arch = "loongarch64")]
        let at = Sysno::fstatat;
        let (flags, dst) = if extended {
            if a3 as u32 & STATX__RESERVED != 0 { return None; }
            (a2 as u32, a4)
        } else if nr == at as usize {
            (a3 as u32, a2)
        } else {
            return None;
        };
        if flags & !(AT_NO_AUTOMOUNT | AT_SYMLINK_NOFOLLOW) != AT_EMPTY_PATH {
            return None;
        }
        if a1 != 0 {
            if crate::mm::check_access(a1, 1).is_err() {
                return None;
            }
            let byte: isize;
            #[cfg(target_arch = "riscv64")]
            unsafe {
                core::arch::asm!(
                    "2: lbu {b}, 0({addr})",
                    "j 4f",
                    "3: li {b}, -1",
                    "4:",
                    ".pushsection __ex_table, \"a\"", ".balign 8",
                    ".quad 2b, 3b", ".popsection",
                    addr = in(reg) a1,
                    b = out(reg) byte,
                    options(nostack),
                );
            }
            #[cfg(target_arch = "loongarch64")]
            unsafe {
                core::arch::asm!(
                    "2: ld.bu {b}, {addr}, 0",
                    "b 4f",
                    "3: addi.d {b}, $zero, -1",
                    "4:",
                    ".pushsection __ex_table, \"a\"", ".balign 8",
                    ".quad 2b, 3b", ".popsection",
                    addr = in(reg) a1,
                    b = out(reg) byte,
                    options(nostack),
                );
            }
            if byte != 0 {
                return None;
            }
        }
        dst
    };
    if dst & 7 != 0 || (dst & (PAGE_SIZE_4K - 1)) > PAGE_SIZE_4K - len {
        return None;
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        crate::mm::write_resident_top_level(dst as *mut u8, cached_bytes, guard).then_some(Ok(0))
    }
    #[cfg(target_arch = "riscv64")]
    {
        // The snapshot is normally eight-byte aligned. Retain the generic
        // copier for a caller that supplies a differently aligned kernel slice.
        let src = cached_bytes.as_ptr().addr();
        if src & 7 != 0 {
            return crate::mm::write_resident_top_level(dst as *mut u8, cached_bytes, guard)
                .then_some(Ok(0));
        }
        crate::mm::check_access(dst, len).ok()?;
        const {
            assert!(core::mem::size_of::<stat>() == 128);
            assert!(core::mem::size_of::<statx>() == 256);
        }
        // Copy one or two aligned blocks without entering the general-purpose
        // copier or touching vector state. Every user store has a fault fixup.
        let failed: usize;
        // SAFETY: src covers the immutable snapshot and dst is a checked,
        // aligned single-page range. Each store can return to the slow path.
        unsafe {
            core::arch::asm!(
                "2:",
                ".irp off, 0,8,16,24,32,40,48,56,64,72,80,88,96,104,112,120",
                "ld {word}, \\off({src})",
                "3: sd {word}, \\off({dst})",
                ".pushsection __ex_table, \"a\"", ".balign 8",
                ".quad 3b, 4f", ".popsection", ".endr",
                "addi {src}, {src}, 128", "addi {dst}, {dst}, 128",
                "bne {src}, {end}, 2b",
                "j 5f", "4: li {failed}, 1", "5:",
                src = inout(reg) src => _, dst = inout(reg) dst => _,
                end = in(reg) src + len, word = out(reg) _,
                failed = inout(reg) 0usize => failed,
                options(nostack),
            );
        }
        (failed == 0).then_some(Ok(0))
    }
}

/// Complete only descriptor queries with an immediately available snapshot.
/// Misses retry the ordinary syscall with all its arguments intact.
#[inline]
pub(crate) fn try_fstat_irq_off(
    uctx: &axhal::uspace::UserContext,
    guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<AxResult<isize>> {
    use crate::{
        file::local_descriptor,
        mm::write_resident_top_level,
    };
    use linux_raw_sys::general::{AT_NO_AUTOMOUNT, AT_SYMLINK_NOFOLLOW, STATX__RESERVED};
    use memory_addr::PAGE_SIZE_4K;
    use syscalls::Sysno;

    let fd = uctx.arg0() as i32;
    if !axtask::SINGLE_CPU || fd < 0
        || !cfg!(any(target_arch = "riscv64", target_arch = "loongarch64"))
    {
        return None;
    }
    let nr = uctx.sysno();
    let extended = nr == Sysno::statx as usize;
    let dst = if nr == Sysno::fstat as usize {
        uctx.arg1()
    } else {
        #[cfg(any(target_arch = "riscv64", target_arch = "x86_64"))]
        let at = Sysno::newfstatat;
        #[cfg(not(any(target_arch = "riscv64", target_arch = "x86_64")))]
        let at = Sysno::fstatat;
        let (flags, dst) = if extended {
            if uctx.arg3() as u32 & STATX__RESERVED != 0 { return None; }
            (uctx.arg2() as u32, uctx.arg4())
        } else if nr == at as usize {
            (uctx.arg3() as u32, uctx.arg2())
        } else {
            return None;
        };
        // Explicit statx sync modes and all pathname walks go to stat_at.
        if flags & !(AT_NO_AUTOMOUNT | AT_SYMLINK_NOFOLLOW) != AT_EMPTY_PATH {
            return None;
        }
        let path = uctx.arg1();
        if path != 0 {
            if crate::mm::check_access(path, 1).is_err() {
                return None;
            }
            let byte: isize;
            #[cfg(target_arch = "riscv64")]
            unsafe {
                core::arch::asm!(
                    "2: lbu {b}, 0({addr})",
                    "j 4f",
                    "3: li {b}, -1",
                    "4:",
                    ".pushsection __ex_table, \"a\"", ".balign 8",
                    ".quad 2b, 3b", ".popsection",
                    addr = in(reg) path,
                    b = out(reg) byte,
                    options(nostack),
                );
            }
            #[cfg(target_arch = "loongarch64")]
            unsafe {
                core::arch::asm!(
                    "2: ld.bu {b}, {addr}, 0",
                    "b 4f",
                    "3: addi.d {b}, $zero, -1",
                    "4:",
                    ".pushsection __ex_table, \"a\"", ".balign 8",
                    ".quad 2b, 3b", ".popsection",
                    addr = in(reg) path,
                    b = out(reg) byte,
                    options(nostack),
                );
            }
            if byte != 0 {
                return None;
            }
        }
        dst
    };

    // Match vm_write's alignment rule. Do not partially overwrite an aliased
    // pathname before a fault on a second page could force a retry.
    let len = if extended { core::mem::size_of::<statx>() } else { core::mem::size_of::<stat>() };
    if dst & 7 != 0 || (dst & (PAGE_SIZE_4K - 1)) > PAGE_SIZE_4K - len {
        return None;
    }

    // SAFETY: UP with IRQs and preemption disabled. try_metadata never sleeps,
    // promotes a lazy file, or performs I/O. Only owned fields leave the borrow.
    let snapshot = unsafe {
        local_descriptor(fd, |entry| {
            let metadata = entry.as_file()?.inner().try_metadata()?;
            Some(metadata_to_kstat(&metadata))
        })
    }??;

    macro_rules! write_snapshot {
        ($ty:ty) => {{
            let value = <$ty>::from(snapshot);
            // SAFETY: RV64/LA64 stat and statx have explicit padding fields.
            // The same conversions as the slow path zero all reserved fields.
            let bytes = unsafe {
                core::slice::from_raw_parts(core::ptr::from_ref(&value).cast::<u8>(), len)
            };
            write_resident_top_level(dst as *mut u8, bytes, guard)
        }};
    }
    let written = if extended { write_snapshot!(statx) } else { write_snapshot!(stat) };
    written.then_some(Ok(0))
}

fn stat_at(dirfd: i32, path: *const c_char, flags: u32) -> AxResult<Kstat> {
    use linux_raw_sys::general::{AT_FDCWD, AT_SYMLINK_NOFOLLOW};

    if let Some(ptr) = path.nullable() {
        // Some ABIs use fstatat(fd, "", ..., AT_EMPTY_PATH) for fstat.
        if flags & AT_EMPTY_PATH == 0 || ptr.vm_read()? != 0 {
            return crate::mm::with_vm_path_info::<true, _>(ptr, |path, separator| {
                let (uid, gid, groups) =
                    super::permission::effective_ids(&current().as_thread().credentials.read());
                let who = AccessIdentity::effective(uid, gid, groups.as_deref().unwrap_or_default());
                let loc = who.lookup_existing_at(
                    dirfd,
                    path,
                    separator,
                    flags & AT_SYMLINK_NOFOLLOW == 0,
                )?;
                Ok(metadata_to_kstat(&loc.metadata()?))
            });
        }
    } else if flags & AT_EMPTY_PATH == 0 {
        return Err(AxError::BadAddress);
    }
    if dirfd == AT_FDCWD {
        Ok(metadata_to_kstat(&FS_CONTEXT.snapshot().current_dir().metadata()?))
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
    with_vm_path(path, |path| {
        let cred = current().as_thread().credentials.read().clone();
        let who = AccessIdentity::new(&cred, flags & AT_EACCESS != 0);
        if path.is_empty() {
            if flags & AT_EMPTY_PATH == 0 {
                return Err(AxError::NotFound);
            }
            if dirfd == AT_FDCWD {
                who.check_location(FS_CONTEXT.snapshot().current_dir(), mode)?;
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
                    path,
                    flags & AT_SYMLINK_NOFOLLOW == 0,
                    Location::lookup_no_follow,
                )
            })?;
            who.check_location(&loc, mode)?;
        }
        Ok(0)
    })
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
    let stats = with_vm_path(path, |path| {
        debug!("sys_statfs <= path: {path:?}");
        statfs(&FS_CONTEXT.snapshot().resolve(path)?.mountpoint().root_location())
    })?;
    buf.vm_write(stats)?;
    Ok(0)
}

pub fn sys_fstatfs(fd: i32, buf: *mut statfs) -> AxResult<isize> {
    debug!("sys_fstatfs <= fd: {fd}");

    buf.vm_write(statfs(File::from_fd(fd)?.inner().location())?)?;
    Ok(0)
}
