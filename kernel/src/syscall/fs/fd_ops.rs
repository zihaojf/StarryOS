use alloc::{format, string::ToString, sync::Arc};
use core::ffi::{c_char, c_int};

use axerrno::{AxError, AxResult};
use axfs::{FS_CONTEXT, FileBackend, FileFlags, OpenOptions, OpenResult};
use axfs_ng_vfs::{DirEntry, FileNode, Location, NodePermission, NodeType, Reference};
use axtask::current;
use bitflags::bitflags;
use linux_raw_sys::general::*;

use super::permission::AccessIdentity;
use crate::{
    file::{
        DescriptorFile, Directory, Ephemeral, File, FileLike, Pipe, add_descriptor, add_file_like,
        close_file_like, current_files, get_file_like, with_fs,
    },
    mm::UserPtr,
    pseudofs::{
        Device,
        dev::{CpuDmaLatency, tty},
    },
    task::AsThread,
};

/// Convert open flags to [`OpenOptions`].
fn flags_to_options(flags: u32) -> OpenOptions {
    let mut options = OpenOptions::new();
    match flags & 0b11 {
        O_RDONLY => options.read(true),
        O_WRONLY => options.write(true),
        _ => options.read(true).write(true),
    };
    if flags & O_APPEND != 0 && flags & O_ACCMODE != O_RDONLY {
        options.append(true);
    }
    if flags & O_PATH != 0 {
        options.path(true);
    }
    if flags & O_DIRECTORY != 0 {
        options.directory(true);
    }
    if flags & O_NOFOLLOW != 0 {
        options.no_follow(true);
    }
    if flags & O_DIRECT != 0 {
        options.direct(true);
    }
    options
}

fn add_to_fd(result: OpenResult, flags: u32) -> AxResult<i32> {
    fn opened<T: FileLike>(file: T, flags: u32) -> AxResult<Arc<T>> {
        let file = Arc::new(file);
        if flags & O_NONBLOCK != 0 {
            file.set_nonblocking(true)?;
        }
        Ok(file)
    }

    let descriptor = match result {
        OpenResult::File(mut file) => {
            // /dev/xx handling
            if file.location().node_type() != NodeType::RegularFile
                && let Ok(device) = file.location().entry().downcast::<Device>()
            {
                let inner = device.inner().as_any();
                if let Some(ptmx) = inner.downcast_ref::<tty::Ptmx>() {
                    // Opening /dev/ptmx creates a new pseudo-terminal
                    let (master, pty_number) = ptmx.create_pty()?;
                    // TODO: this is cursed
                    let pts = FS_CONTEXT.lock().resolve("/dev/pts")?;
                    let entry = DirEntry::new_file(
                        FileNode::new(master),
                        NodeType::CharacterDevice,
                        Reference::new(Some(pts.entry().clone()), pty_number.to_string()),
                    );
                    let loc = Location::new(file.location().mountpoint().clone(), entry);
                    file = axfs::File::new(FileBackend::Direct(loc), file.flags());
                } else if inner.is::<CpuDmaLatency>() && flags & O_PATH == 0 {
                    let loc = file.location();
                    let entry = loc.entry();
                    let handle = device.with_ops(Arc::new(CpuDmaLatency::open()));
                    let entry = DirEntry::new_file(
                        FileNode::new(handle),
                        NodeType::CharacterDevice,
                        Reference::new(entry.parent(), entry.name().to_string()),
                    );
                    let loc = Location::new(loc.mountpoint().clone(), entry);
                    let access = file.flags() & !FileFlags::APPEND;
                    file = axfs::File::new(FileBackend::Direct(loc), access | FileFlags::CONTROL);
                } else if inner.is::<tty::CurrentTty>() {
                    let term = current()
                        .as_thread()
                        .proc_data
                        .proc
                        .group()
                        .session()
                        .terminal()
                        .ok_or(AxError::NotFound)?;
                    let path = if term.is::<tty::NTtyDriver>() {
                        "/dev/console".to_string()
                    } else if let Some(pts) = term.downcast_ref::<tty::PtyDriver>() {
                        format!("/dev/pts/{}", pts.pty_number())
                    } else {
                        panic!("unknown terminal type")
                    };
                    let loc = FS_CONTEXT.lock().resolve(&path)?;
                    file = axfs::File::new(FileBackend::Direct(loc), file.flags());
                }
            }
            if flags & (O_SYNC | O_DSYNC) != 0 && file.location().filesystem().name() == "ext4" {
                file.set_sync_writes(true);
            }
            DescriptorFile::Fs(opened(File::new(file), flags)?)
        }
        OpenResult::Dir(dir) => DescriptorFile::Other(opened(Directory::new(dir), flags)?),
    };
    add_descriptor(descriptor, flags & O_CLOEXEC != 0)
}

enum OpenTarget {
    Location(Location),
    Ephemeral(Ephemeral),
}

#[inline]
pub(crate) fn simple_create_access(flags: u32) -> Option<FileFlags> {
    const SIMPLE: u32 = O_ACCMODE | O_CREAT | O_TRUNC | O_EXCL | O_CLOEXEC | O_LARGEFILE | O_NOFOLLOW;
    let access = match flags & O_ACCMODE {
        O_RDONLY => FileFlags::READ,
        O_WRONLY => FileFlags::WRITE,
        O_RDWR => FileFlags::READ | FileFlags::WRITE,
        _ => FileFlags::empty(),
    };
    (flags & !SIMPLE == 0 && !access.is_empty()).then_some(access)
}

fn create_regular(
    parent: Location, name: &str, opts: &axfs_ng_vfs::OpenOptions, flags: u32,
) -> AxResult<OpenTarget> {
    let parent = if let Some(access) = simple_create_access(flags) {
        match Ephemeral::create(parent, name, opts, access)? {
            Ok(handle) => return Ok(OpenTarget::Ephemeral(handle)),
            Err(parent) => parent,
        }
    } else {
        parent
    };
    parent.open_file(name, opts).map(OpenTarget::Location)
}

/// Only a new regular file can complete here. Existing names, including
/// symlinks, always retry sys_openat for EXCL, TRUNC and access semantics.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn try_create_irq_off(
    uctx: &axhal::uspace::UserContext, thread: &crate::task::Thread,
    guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<isize> {
    let flags = uctx.arg2() as u32;
    if flags & O_CREAT == 0 || uctx.arg0() as i32 != AT_FDCWD
        || !axtask::SINGLE_CPU || axtask::future::has_realtime_timer()
    {
        return None;
    }
    let access = simple_create_access(flags)?;
    // These NoPreemptRwLocks have no spin or wait path on UP.
    let gid = {
        let cred = unsafe { thread.credentials.read_irq_off(guard) };
        if cred.uid.effective != 0 { return None; }
        cred.gid.effective
    };
    let install = |parent: Location, name: axfs_ng_vfs::NameKey<'_>| {
        // As in AccessIdentity::check_location, root has W_OK | X_OK
        // for any directory. as_dir() below rejects other types.
        let mode = NodePermission::from_bits_truncate(
            (uctx.arg3() as u32 & !thread.proc_data.umask()) as u16,
        );
        let limit = unsafe { thread.proc_data.rlim.read_irq_off(guard) }[RLIMIT_NOFILE].current;
        let make = || {
            let file = Ephemeral::try_create_irq_off(parent, name, mode, gid, access)?;
            Some(crate::file::FileDescriptor {
                inner: DescriptorFile::Ephemeral(file),
                cloexec: flags & O_CLOEXEC != 0,
            })
        };
        // SAFETY: synchronous create at syscall entry. The nonblocking
        // filesystem operation does not access the descriptor table.
        let fd = unsafe {
            crate::file::with_local_files_mut(thread, guard, |table| {
                table.try_install_next_with(limit as usize, make)
            })
        }?;
        Some(fd as isize)
    };
    let load = crate::mm::resident_path_reader(uctx.arg1(), guard)?;
    let mut leaf = [0; 8];
    // SAFETY: UP guard is still active and the loader only reads resident
    // user words, with an exception fixup on each access.
    if let Some((parent, key)) = unsafe { FS_CONTEXT.try_recent_create_parent(load, &mut leaf) } {
        return install(parent, key);
    }
    crate::mm::with_resident_path_words(uctx.arg1() as _, guard, |path, sep| {
        let name = &path[sep.map_or(0, |n| n + 1)..];
        if name.is_empty() || name.len() > 16 { return None; }
        let parent = FS_CONTEXT.try_create_parent_irq_off(path, sep)?;
        install(parent, axfs_ng_vfs::NameKey::new(name))
    })
}

/// Open or create a file.
/// fd: file descriptor
/// filename: file path to be opened or created
/// flags: open flags
/// mode: see man 7 inode
/// return new file descriptor if succeed, or return -1.
pub fn sys_openat(
    dirfd: c_int,
    path: *const c_char,
    flags: i32,
    mode: __kernel_mode_t,
) -> AxResult<isize> {
    crate::mm::with_vm_path_info::<true, _>(path, |path, separator| {
        debug!("sys_openat <= {dirfd} {path:?} {flags:#o} {mode:#o}");

        let curr = current();
        let thread = curr.as_thread();
        let (uid, gid, groups) = {
            let cred = thread.credentials.read();
            let uid = cred.uid.effective;
            let gid = cred.gid.effective;
            let groups = if uid == 0 {
                None
            } else {
                match cred.groups.as_ref() {
                    [] => None,
                    [group] if *group == gid => None,
                    _ => Some(cred.groups.clone()),
                }
            };
            (uid, gid, groups)
        };
        let groups = groups.as_deref().unwrap_or_default();
        let who = AccessIdentity::effective(uid, gid, groups);
        let mut flags = flags as u32;
        if flags & O_PATH != 0 {
            flags &= O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC;
        }
        let create = flags & O_CREAT != 0;
        let exclusive = create && flags & O_EXCL != 0;
        if create && flags & O_DIRECTORY != 0 {
            return Err(AxError::InvalidInput);
        }
        let mut created = false;
        let base = if path.starts_with('/') {
            AT_FDCWD
        } else {
            dirfd
        };
        let target = if !create && separator.is_some() {
            // No creation callback or single-component shortcut is needed.
            // Keep the original ancestor, final access and symlink checks.
            with_fs(base, |fs| {
                who.lookup_split(fs, path, separator, flags & O_NOFOLLOW == 0, Location::lookup_no_follow)
                    .map(OpenTarget::Location)
            })
        } else if create
            && uid == 0
            && base == AT_FDCWD
            && let Some(sep) = separator
            && let Some(dir) = FS_CONTEXT.recent_parent_at(path, Some(sep))
            && dir.is_dir()
            && who.check_location(&dir, W_OK | X_OK).is_ok()
        {
            let name = &path[sep + 1..];
            let opts = axfs_ng_vfs::OpenOptions {
                create: true,
                create_new: true,
                node_type: NodeType::RegularFile,
                permission: NodePermission::from_bits_truncate(
                    (mode & !thread.proc_data.umask()) as u16,
                ),
                user: Some((uid, gid)),
                supplementary_groups: groups,
            };
            match create_regular(dir, name, &opts, flags) {
                Ok(target) => {
                    created = true;
                    Ok(target)
                }
                Err(e) if !exclusive && e.canonicalize() == AxError::AlreadyExists => {
                    with_fs(base, |fs| {
                        who.lookup(fs, path, flags & O_NOFOLLOW == 0, Location::lookup_no_follow)
                            .map(OpenTarget::Location)
                    })
                }
                Err(e) => Err(e),
            }
        } else {
            with_fs(base, |fs| {
            let cwd = fs.current_dir();
            let short = super::permission::short_relative(path);
            // Only the last ordinary component takes the fast path. A
            // cached prefix still checks every ancestor for search access.
            let parent = if create {
                match short {
                    Some((None, name)) => Some((None, name)),
                    Some((Some(p), name)) if who.check_location(cwd, X_OK).is_ok() => {
                        Some((Some(cwd.lookup_no_follow(p)?), name))
                    }
                    None => {
                        let searchable = |dir: &Location| who.check_location(dir, X_OK).is_ok();
                        let check: Option<&dyn Fn(&Location) -> bool> =
                            if uid == 0 { None } else { Some(&searchable) };
                        fs.checked_prefix(path, check)
                    }.map(|(dir, name)| (Some(dir), name)),
                    _ => None,
                }
            } else {
                None
            };
            if let Some((parent, name)) = parent
                && let dir = parent.as_ref().unwrap_or(cwd)
                && dir.is_dir()
                && who.check_location(dir, W_OK | X_OK).is_ok()
            {
                let opts = axfs_ng_vfs::OpenOptions {
                    create: true,
                    create_new: true,
                    node_type: NodeType::RegularFile,
                    permission: NodePermission::from_bits_truncate(
                        (mode & !thread.proc_data.umask()) as u16,
                    ),
                    user: Some((uid, gid)),
                    supplementary_groups: groups,
                };
                let dir = parent.unwrap_or_else(|| cwd.clone());
                match create_regular(dir, name, &opts, flags) {
                    Ok(target) => {
                        created = true;
                        return Ok(target);
                    }
                    Err(e) if !exclusive && e.canonicalize() == AxError::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
            if let Some((None, name)) = short {
                who.check_location(cwd, X_OK)?;
                match cwd.lookup_no_follow(name) {
                    Ok(_) if exclusive => return Err(AxError::AlreadyExists),
                    Ok(loc) if loc.node_type() != NodeType::Symlink || flags & O_NOFOLLOW != 0 => {
                        return Ok(OpenTarget::Location(loc));
                    }
                    Err(err) if !create || err.canonicalize() != AxError::NotFound => return Err(err),
                    _ => {}
                }
            }
            who.lookup(
                fs,
                path,
                !exclusive && flags & O_NOFOLLOW == 0,
                |dir, name| {
                    if create && who.check_location(dir, W_OK | X_OK).is_ok() {
                        let opts = axfs_ng_vfs::OpenOptions {
                            create: true,
                            create_new: true,
                            node_type: NodeType::RegularFile,
                            permission: NodePermission::from_bits_truncate(
                                (mode & !thread.proc_data.umask()) as u16,
                            ),
                            user: Some((uid, gid)),
                            supplementary_groups: groups,
                        };
                        loop {
                            match dir.open_file(name, &opts) {
                                Ok(loc) => {
                                    created = true;
                                    return Ok(loc);
                                }
                                Err(e) if !exclusive && e.canonicalize() == AxError::AlreadyExists => {
                                    match dir.lookup_no_follow(name) {
                                        Ok(loc) => return Ok(loc),
                                        Err(le) if le.canonicalize() == AxError::NotFound => continue,
                                        Err(le) => return Err(le),
                                    }
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    loop {
                        match dir.lookup_no_follow(name) {
                            Ok(loc) => return Ok(loc),
                            Err(e) if e.canonicalize() == AxError::NotFound && create => {}
                            Err(e) => return Err(e),
                        }
                        who.check_location(dir, W_OK | X_OK)?;
                        let opts = axfs_ng_vfs::OpenOptions {
                            create: true,
                            create_new: true,
                            node_type: NodeType::RegularFile,
                            permission: NodePermission::from_bits_truncate(
                                (mode & !thread.proc_data.umask()) as u16,
                            ),
                            user: Some((uid, gid)),
                            supplementary_groups: groups,
                        };
                        match dir.open_file(name, &opts) {
                            Ok(loc) => {
                                created = true;
                                return Ok(loc);
                            }
                            // Another creator won. Resolve the actual winner, including symlinks.
                            Err(e) if !exclusive && e.canonicalize() == AxError::AlreadyExists => {
                                continue;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                },
            ).map(OpenTarget::Location)
        })
        }?;
        let loc = match target {
            OpenTarget::Location(loc) => loc,
            OpenTarget::Ephemeral(handle) => {
                return add_descriptor(DescriptorFile::Ephemeral(handle), flags & O_CLOEXEC != 0)
                    .map(|fd| fd as isize);
            }
        };
        if !created && exclusive {
            return Err(AxError::AlreadyExists);
        }
        if flags & O_DIRECTORY != 0 {
            loc.check_is_dir()?;
        }
        if flags & O_PATH == 0 {
            if loc.node_type() == NodeType::Symlink {
                return Err(AxError::FilesystemLoop);
            }
            let mut required = match flags & O_ACCMODE {
                O_RDONLY => R_OK,
                O_WRONLY => W_OK,
                _ => R_OK | W_OK,
            };
            if flags & O_TRUNC != 0 {
                required |= W_OK;
            }
            if loc.is_dir() && (create || required & W_OK != 0) {
                return Err(AxError::IsADirectory);
            }
            // The creating open already obtained write permission on the parent.
            // The new inode's mode governs subsequent opens.
            if !created {
                who.check_location(&loc, required)?;
            }
        }
        let opts = flags_to_options(flags);
        let opened = if created {
            opts.open_loc_created(loc)?
        } else if flags & (O_PATH | O_TRUNC) == O_TRUNC && loc.node_type() == NodeType::RegularFile {
            opts.open_loc_truncated(loc)?
        } else {
            opts.open_loc(loc)?
        };
        add_to_fd(opened, flags).map(|fd| fd as isize)
    })
}

/// Open a file by `filename` and insert it into the file descriptor table.
///
/// Return its index in the file table (`fd`). Return `EMFILE` if it already
/// has the maximum number of files open.
#[cfg(target_arch = "x86_64")]
pub fn sys_open(path: *const c_char, flags: i32, mode: __kernel_mode_t) -> AxResult<isize> {
    sys_openat(AT_FDCWD as _, path, flags, mode)
}

pub fn sys_close(fd: c_int) -> AxResult<isize> {
    debug!("sys_close <= {fd}");
    close_file_like(fd)?;
    Ok(0)
}

bitflags! {
    #[derive(Debug, Clone, Copy)]
    struct CloseRangeFlags: u32 {
        const UNSHARE = 1 << 1;
        const CLOEXEC = 1 << 2;
    }
}

pub fn sys_close_range(first: u32, last: u32, flags: u32) -> AxResult<isize> {
    if last < first {
        return Err(AxError::InvalidInput);
    }
    let flags = CloseRangeFlags::from_bits(flags).ok_or(AxError::InvalidInput)?;
    debug!("sys_close_range <= fds: [{first}, {last}], flags: {flags:?}");
    if flags.contains(CloseRangeFlags::UNSHARE) {
        current().as_thread().unshare_files();
    }

    let cloexec = flags.contains(CloseRangeFlags::CLOEXEC);
    current_files().write().close_range(first as usize, last as usize, cloexec);
    Ok(0)
}

fn dup_fd(old_fd: c_int, min_fd: usize, cloexec: bool) -> AxResult<isize> {
    let limit = current().as_thread().proc_data.rlim.read()[RLIMIT_NOFILE].current;
    let files = current_files();
    let mut table = files.write();
    let mut entry = table
        .get(old_fd as usize)
        .cloned()
        .ok_or(AxError::BadFileDescriptor)?;
    if min_fd as u64 >= limit || min_fd > c_int::MAX as usize {
        return Err(AxError::InvalidInput);
    }
    entry.cloexec = cloexec;
    table
        .add_in_range(entry, min_fd, limit as usize)
        .map(|fd| fd as isize)
}

pub fn sys_dup(old_fd: c_int) -> AxResult<isize> {
    debug!("sys_dup <= {old_fd}");
    let file = get_file_like(old_fd)?;
    add_file_like(file, false).map(|fd| fd as isize)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_dup2(old_fd: c_int, new_fd: c_int) -> AxResult<isize> {
    if old_fd == new_fd {
        get_file_like(new_fd)?;
        return Ok(new_fd as _);
    }
    sys_dup3(old_fd, new_fd, 0)
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Dup3Flags: c_int {
        const O_CLOEXEC = O_CLOEXEC as _; // Close on exec
    }
}

pub fn sys_dup3(old_fd: c_int, new_fd: c_int, flags: c_int) -> AxResult<isize> {
    let flags = Dup3Flags::from_bits(flags).ok_or(AxError::InvalidInput)?;
    debug!("sys_dup3 <= old_fd: {old_fd}, new_fd: {new_fd}, flags: {flags:?}");

    if old_fd == new_fd {
        return Err(AxError::InvalidInput);
    }

    let files = current_files();
    let mut fd_table = files.write();
    let mut f = fd_table
        .get(old_fd as _)
        .cloned()
        .ok_or(AxError::BadFileDescriptor)?;
    f.cloexec = flags.contains(Dup3Flags::O_CLOEXEC);

    fd_table.remove(new_fd as _);
    fd_table
        .add_at(new_fd as _, f)
        .map_err(|_| AxError::BadFileDescriptor)?;

    Ok(new_fd as _)
}

pub fn sys_fcntl(fd: c_int, cmd: c_int, arg: usize) -> AxResult<isize> {
    debug!("sys_fcntl <= fd: {fd} cmd: {cmd} arg: {arg}");

    match cmd as u32 {
        F_DUPFD => dup_fd(fd, arg, false),
        F_DUPFD_CLOEXEC => dup_fd(fd, arg, true),
        F_SETLK | F_SETLKW => Ok(0),
        F_OFD_SETLK | F_OFD_SETLKW => Ok(0),
        F_GETLK | F_OFD_GETLK => {
            let arg = UserPtr::<flock64>::from(arg);
            arg.get_as_mut()?.l_type = F_UNLCK as _;
            Ok(0)
        }
        F_SETFL => {
            get_file_like(fd)?.set_nonblocking(arg & (O_NONBLOCK as usize) > 0)?;
            Ok(0)
        }
        F_GETFL => {
            let f = get_file_like(fd)?;

            let mut ret = 0;
            if f.nonblocking() {
                ret |= O_NONBLOCK;
            }

            let perm = NodePermission::from_bits_truncate(f.stat()?.mode as _);
            if perm.contains(NodePermission::OWNER_WRITE) {
                if perm.contains(NodePermission::OWNER_READ) {
                    ret |= O_RDWR;
                } else {
                    ret |= O_WRONLY;
                }
            }

            Ok(ret as _)
        }
        F_GETFD => {
            let cloexec = current_files()
                .read()
                .get(fd as _)
                .ok_or(AxError::BadFileDescriptor)?
                .cloexec;
            Ok(if cloexec { FD_CLOEXEC as _ } else { 0 })
        }
        F_SETFD => {
            let cloexec = arg & FD_CLOEXEC as usize != 0;
            current_files().write().set_cloexec(fd as _, cloexec)?;
            Ok(0)
        }
        F_GETPIPE_SZ => {
            let pipe = Pipe::from_fd(fd)?;
            Ok(pipe.capacity() as _)
        }
        F_SETPIPE_SZ => {
            let pipe = Pipe::from_fd(fd)?;
            pipe.resize(arg)?;
            Ok(0)
        }
        _ => {
            warn!("unsupported fcntl parameters: cmd: {cmd}");
            Ok(0)
        }
    }
}

pub fn sys_flock(fd: c_int, operation: c_int) -> AxResult<isize> {
    debug!("flock <= fd: {fd}, operation: {operation}");
    // TODO: flock
    Ok(0)
}
