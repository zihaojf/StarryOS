use axerrno::{AxError, AxResult};
use axfs_ng_vfs::{Location, NodeType};
use linux_raw_sys::general::X_OK;

use crate::task::Credentials;

// Pin the supplementary groups only when they may affect an access check.
// Root does not consult them and the effective gid is checked separately.
#[inline]
pub(super) fn effective_ids(cred: &Credentials) -> (u32, u32, Option<alloc::sync::Arc<[u32]>>) {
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
}

pub(super) struct AccessIdentity<'a> {
    uid: u32,
    gid: u32,
    groups: &'a [u32],
}

pub(super) fn short_relative(path: &str) -> Option<(Option<&str>, &str)> {
    if path.starts_with('/') {
        return None;
    }
    let valid = |s: &str| !s.is_empty() && !matches!(s, "." | "..");
    match path.split_once('/') {
        Some((parent, leaf)) if valid(parent) && valid(leaf) && !leaf.contains('/') => {
            Some((Some(parent), leaf))
        }
        None if valid(path) => Some((None, path)),
        _ => None,
    }
}

impl<'a> AccessIdentity<'a> {
    pub(super) fn effective(uid: u32, gid: u32, groups: &'a [u32]) -> Self {
        Self { uid, gid, groups }
    }

    pub(super) fn new(cred: &'a Credentials, effective: bool) -> Self {
        Self {
            uid: if effective {
                cred.uid.effective
            } else {
                cred.uid.real
            },
            gid: if effective {
                cred.gid.effective
            } else {
                cred.gid.real
            },
            groups: &cred.groups,
        }
    }

    pub(super) fn check(
        &self,
        owner: u32,
        group: u32,
        perms: u32,
        dir: bool,
        mode: u32,
    ) -> AxResult<()> {
        let allowed = if self.uid == 0 {
            dir || mode & X_OK == 0 || perms & 0o111 != 0
        } else {
            let shift = if self.uid == owner {
                6
            } else if self.gid == group || self.groups.contains(&group) {
                3
            } else {
                0
            };
            (perms >> shift) & mode == mode
        };
        if allowed {
            Ok(())
        } else {
            Err(AxError::PermissionDenied)
        }
    }

    pub(super) fn check_location(&self, loc: &Location, mode: u32) -> AxResult<()> {
        if mode == 0 || (self.uid == 0 && (mode & X_OK == 0 || loc.is_dir())) {
            return Ok(());
        }
        let meta = loc.metadata()?;
        self.check(
            meta.uid,
            meta.gid,
            meta.mode.bits() as u32,
            meta.node_type == NodeType::Directory,
            mode,
        )
    }

    pub(super) fn lookup_at(
        &self,
        dirfd: i32,
        path: &str,
        follow: bool,
    ) -> AxResult<Location> {
        let base = if path.starts_with('/') {
            linux_raw_sys::general::AT_FDCWD
        } else {
            dirfd
        };
        crate::file::with_fs(base, |fs| {
            self.lookup(fs, path, follow, Location::lookup_no_follow)
        })
    }

    // `separator` is the last slash in this kernel-owned path. Existing
    // files may reuse the same parent proof as create and unlink. Only
    // root can omit the per-ancestor search callback in checked_parent.
    #[inline]
    pub(super) fn lookup_existing_at(
        &self, dirfd: i32, path: &str, separator: Option<usize>, follow: bool,
    ) -> AxResult<Location> {
        use axfs_ng_vfs::path::{DOT, DOTDOT, MAX_NAME_LEN};
        use linux_raw_sys::general::AT_FDCWD;

        let base = if path.starts_with('/') { AT_FDCWD } else { dirfd };
        if self.uid == 0 && base == AT_FDCWD
            && let Some(sep) = separator
            && path.as_bytes().get(sep) == Some(&b'/')
            && let name = &path[sep + 1..]
            && !name.is_empty() && name.len() <= MAX_NAME_LEN
            && name != DOT && name != DOTDOT
            && let epoch = axfs_ng_vfs::path_epoch()
            && let Some(parent) = axfs::FS_CONTEXT.recent_parent_at(path, separator)
            && epoch == axfs_ng_vfs::path_epoch()
        {
            self.check_location(&parent, X_OK)?;
            // Consult the live directory cache on every call. Dynamic
            // entries, mount crossings and symlinks that need following
            // go through the ordinary resolver with its full fs snapshot.
            if let Some(loc) = parent.into_cached_child(name, follow)? {
                return Ok(loc);
            }
        }
        crate::file::with_fs(base, |fs| {
            self.lookup_split(fs, path, separator, follow, Location::lookup_no_follow)
        })
    }

    fn checked_prefix<'path>(
        &self, fs: &axfs::FsContext, path: &'path str, separator: Option<usize>,
    ) -> Option<(Location, &'path str)> {
        let sep = separator?;
        if path.as_bytes().get(sep) != Some(&b'/') {
            return None;
        }
        let searchable = |dir: &Location| self.check_location(dir, X_OK).is_ok();
        let check: Option<&dyn Fn(&Location) -> bool> =
            if self.uid == 0 { None } else { Some(&searchable) };
        fs.checked_parent(&path[..sep], &path[sep + 1..], check)
    }

    // Check search permission before traversing each directory, including those
    // reached through a symlink or followed by "." or "..".
    pub(super) fn lookup(
        &self,
        fs: &axfs::FsContext,
        path: &str,
        follow: bool,
        lookup_leaf: impl FnMut(&Location, &str) -> AxResult<Location>,
    ) -> AxResult<Location> {
        let separator = path.as_bytes().iter().rposition(|&c| c == b'/');
        self.lookup_split(fs, path, separator, follow, lookup_leaf)
    }

    // The last slash is from the same owned kernel pathname snapshot.
    // A symlink or a stale prefix still takes the full walk below.
    pub(super) fn lookup_split(
        &self,
        fs: &axfs::FsContext,
        path: &str,
        separator: Option<usize>,
        follow: bool,
        mut lookup_leaf: impl FnMut(&Location, &str) -> AxResult<Location>,
    ) -> AxResult<Location> {
        if path.is_empty() {
            return Err(AxError::NotFound);
        }
        if let Some((parent, name)) = self.checked_prefix(fs, path, separator) {
            self.check_location(&parent,X_OK)?;
            let leaf = lookup_leaf(&parent, name)?;
            if !follow || leaf.node_type() != NodeType::Symlink { return Ok(leaf); }
        }
        let mut path = alloc::borrow::Cow::Borrowed(path);
        let mut dir = fs.current_dir().clone();
        let mut links = 0;
        'resolve: loop {
            if path.starts_with('/') {
                dir = fs.root_dir().clone();
            }
            let mut parts = path.split('/').filter(|p| !p.is_empty()).peekable();
            while let Some(name) = parts.next() {
                dir.check_is_dir()?;
                self.check_location(&dir, X_OK)?;
                if name == ".." && dir.ptr_eq(fs.root_dir()) {
                    continue;
                }
                let last = parts.peek().is_none();
                let loc = if last && !path.ends_with('/') {
                    lookup_leaf(&dir, name)?
                } else {
                    dir.lookup_no_follow(name)?
                };
                if loc.node_type() == NodeType::Symlink && (follow || !last || path.ends_with('/'))
                {
                    links += 1;
                    if links > axfs::SYMLINKS_MAX {
                        return Err(AxError::FilesystemLoop);
                    }
                    let mut next = loc.read_link()?;
                    if next.is_empty() {
                        return Err(AxError::NotFound);
                    }
                    for rest in parts {
                        next.push('/');
                        next.push_str(rest);
                    }
                    if path.ends_with('/') {
                        next.push('/');
                    }
                    if next.len() >= linux_raw_sys::general::PATH_MAX as usize {
                        return Err(AxError::NameTooLong);
                    }
                    path = alloc::borrow::Cow::Owned(next);
                    continue 'resolve;
                }
                dir = loc;
            }
            if path.ends_with('/') {
                dir.check_is_dir()?;
            }
            return Ok(dir);
        }
    }
}
