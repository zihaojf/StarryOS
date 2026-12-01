use alloc::{string::String, sync::Arc, vec};
use core::{
    iter,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::Context,
};

use axpoll::{IoEvents, Pollable};
use hashbrown::HashMap;
use inherit_methods_macro::inherit_methods;

use crate::{
    DirEntry, DirEntrySink, Filesystem, FilesystemOps, Metadata, MetadataUpdate, Mutex, MutexGuard,
    NodeFlags, NodePermission, NodeType, OpenOptions, TypeMap, VfsError, VfsResult,
    path::{DOT, DOTDOT, PathBuf},
};

#[derive(Debug)]
struct Device {
    id: u64,
    root: DirEntry,
}

impl Drop for Device {
    fn drop(&mut self) {
        if let Ok(dir) = self.root.as_dir() {
            dir.forget();
        }
    }
}

#[derive(Debug)]
pub struct Mountpoint {
    /// Root dir entry in the mountpoint.
    root: DirEntry,
    /// Location in the parent mountpoint.
    location: Option<Location>,
    /// Children of the mountpoint.
    children: Mutex<HashMap<usize, Arc<Self>>>,
    /// Device ID
    device: Arc<Device>,
    unbindable: AtomicBool,
}

impl Mountpoint {
    pub fn new(fs: &Filesystem, location_in_parent: Option<Location>) -> Arc<Self> {
        static DEVICE_COUNTER: AtomicU64 = AtomicU64::new(1);

        let root = fs.root_dir();
        Arc::new(Self {
            root: root.clone(),
            location: location_in_parent,
            children: Mutex::default(),
            device: Arc::new(Device {
                id: DEVICE_COUNTER.fetch_add(1, Ordering::Relaxed),
                root,
            }),
            unbindable: AtomicBool::new(false),
        })
    }

    pub fn new_root(fs: &Filesystem) -> Arc<Self> {
        Self::new(fs, None)
    }

    pub fn root_location(self: &Arc<Self>) -> Location {
        Location::new(self.clone(), self.root.clone())
    }

    /// Returns the location in the parent mountpoint.
    pub fn location(&self) -> Option<Location> {
        self.location.clone()
    }

    pub fn is_root(&self) -> bool {
        self.location.is_none()
    }

    pub fn device(self: &Arc<Self>) -> u64 {
        self.device.id
    }
}

#[derive(Debug, Clone)]
pub struct Location {
    mountpoint: Arc<Mountpoint>,
    entry: DirEntry,
}

#[inherit_methods(from = "self.entry")]
impl Location {
    pub fn inode(&self) -> u64;

    pub fn filesystem(&self) -> &dyn FilesystemOps;

    pub fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> VfsResult<u64>;

    pub fn sync(&self, data_only: bool) -> VfsResult<()>;

    pub fn is_file(&self) -> bool;

    pub fn is_dir(&self) -> bool;

    pub fn node_type(&self) -> NodeType;

    pub fn read_link(&self) -> VfsResult<String>;

    pub fn ioctl(&self, cmd: u32, arg: usize) -> VfsResult<usize>;

    pub fn flags(&self) -> NodeFlags;

    pub fn user_data(&self) -> MutexGuard<'_, TypeMap>;
}

impl Location {
    pub fn new(mountpoint: Arc<Mountpoint>, entry: DirEntry) -> Self {
        Self { mountpoint, entry }
    }

    fn wrap(&self, entry: DirEntry) -> Self {
        Self::new(self.mountpoint.clone(), entry)
    }

    pub fn mountpoint(&self) -> &Arc<Mountpoint> {
        &self.mountpoint
    }

    pub fn entry(&self) -> &DirEntry {
        &self.entry
    }

    pub fn is_root_of_mount(&self) -> bool {
        self.entry.ptr_eq(&self.mountpoint.root)
    }

    // Cross stacked mount roots to find this entry in its parent directory.
    fn visible_entry(&self) -> &Self {
        let mut loc = self;
        while loc.is_root_of_mount() {
            let Some(covered) = loc.mountpoint.location.as_ref() else {
                break;
            };
            loc = covered;
        }
        loc
    }

    pub fn name(&self) -> &str {
        self.visible_entry().entry.name()
    }

    pub fn parent(&self) -> Option<Self> {
        let loc = self.visible_entry();
        loc.entry.parent().map(|entry| loc.wrap(entry))
    }

    pub fn is_root(&self) -> bool {
        self.mountpoint.is_root() && self.entry.is_root_of_mount()
    }

    pub fn check_is_dir(&self) -> VfsResult<()> {
        self.entry.as_dir().map(|_| ())
    }

    pub fn check_is_file(&self) -> VfsResult<()> {
        self.entry.as_file().map(|_| ())
    }

    pub fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.entry.metadata()?;
        metadata.device = self.mountpoint.device();
        Ok(metadata)
    }

    pub fn absolute_path(&self) -> VfsResult<PathBuf> {
        let mut components = vec![];
        let mut cur = self.clone();
        while let Some(parent) = cur.parent() {
            components.push(String::from(cur.name()));
            cur = parent;
        }
        Ok(iter::once("/")
            .chain(components.iter().map(String::as_str).rev())
            .collect())
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mountpoint, &other.mountpoint) && self.entry.ptr_eq(&other.entry)
    }

    pub fn is_mountpoint(&self) -> bool {
        self.entry.covered()
            && self
                .mountpoint
                .children
                .lock()
                .contains_key(&self.entry.mount_key())
    }

    fn resolve_mountpoint(mut self) -> Self {
        while self.entry.covered() {
            let child = self
                .mountpoint
                .children
                .lock()
                .get(&self.entry.mount_key())
                .cloned();
            let Some(child) = child else { break };
            self = child.root_location();
        }
        self
    }

    pub fn lookup_no_follow(&self, name: &str) -> VfsResult<Self> {
        Ok(match name {
            DOT => self.clone(),
            DOTDOT => self.parent().unwrap_or_else(|| self.clone()),
            _ => {
                let loc = Self::new(self.mountpoint.clone(), self.entry.as_dir()?.lookup(name)?);
                loc.resolve_mountpoint()
            }
        })
    }

    pub fn create(
        &self,
        name: &str,
        node_type: NodeType,
        permission: NodePermission,
    ) -> VfsResult<Self> {
        self.entry
            .as_dir()?
            .create(name, node_type, permission)
            .map(|entry| self.wrap(entry))
    }

    pub fn link(&self, name: &str, node: &Self) -> VfsResult<Self> {
        if !Arc::ptr_eq(&self.mountpoint, &node.mountpoint) {
            return Err(VfsError::CrossesDevices);
        }
        self.entry
            .as_dir()?
            .link(name, &node.entry)
            .map(|entry| self.wrap(entry))
    }

    pub fn rename(&self, src_name: &str, dst_dir: &Self, dst_name: &str) -> VfsResult<()> {
        if !Arc::ptr_eq(&self.mountpoint, &dst_dir.mountpoint) {
            return Err(VfsError::CrossesDevices);
        }
        if !self.ptr_eq(dst_dir) && self.entry.is_ancestor_of(&dst_dir.entry)? {
            return Err(VfsError::InvalidInput);
        }
        self.entry
            .as_dir()?
            .rename(src_name, dst_dir.entry.as_dir()?, dst_name)
    }

    pub fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        self.entry.as_dir()?.unlink(name, is_dir)
    }

    pub fn open_file(&self, name: &str, options: &OpenOptions) -> VfsResult<Location> {
        self.entry
            .as_dir()?
            .open_file(name, options)
            .map(|entry| self.wrap(entry).resolve_mountpoint())
    }

    pub fn read_dir(&self, offset: u64, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        self.entry.as_dir()?.read_dir(offset, sink)
    }

    pub fn mount(&self, fs: &Filesystem) -> VfsResult<Arc<Mountpoint>> {
        self.check_is_dir()?;
        self.attach(Mountpoint::new(fs, Some(self.clone())))
    }

    fn attach(&self, mount: Arc<Mountpoint>) -> VfsResult<Arc<Mountpoint>> {
        use hashbrown::hash_map::Entry;
        match self
            .mountpoint
            .children
            .lock()
            .entry(self.entry.mount_key())
        {
            Entry::Occupied(_) => Err(VfsError::ResourceBusy),
            Entry::Vacant(slot) => {
                slot.insert(mount.clone());
                self.entry.add_covering();
                Ok(mount)
            }
        }
    }

    pub fn bind_mount(&self, source: &Self, recursive: bool) -> VfsResult<()> {
        if self.is_dir() != source.is_dir() {
            return Err(VfsError::NotADirectory);
        }
        if source.mountpoint.unbindable.load(Ordering::Acquire) {
            return Err(VfsError::InvalidInput);
        }
        // Snapshot the tree before attaching anything: the target may be in the source.
        let mut plan = vec![(source.clone(), None)];
        if recursive {
            let mut index = 0;
            while index < plan.len() {
                let from = plan[index].0.clone();
                for child in from.mountpoint.children.lock().values() {
                    let covered = child.location.as_ref().unwrap();
                    if !child.unbindable.load(Ordering::Acquire)
                        && from.entry.is_ancestor_of(&covered.entry)?
                    {
                        plan.push((child.root_location(), Some((index, covered.entry.clone()))));
                    }
                }
                index += 1;
            }
        }
        let mut copies: alloc::vec::Vec<Arc<Mountpoint>> =
            alloc::vec::Vec::with_capacity(plan.len());
        for (from, parent) in plan {
            let target = match parent {
                Some((index, entry)) => Self::new(copies[index].clone(), entry),
                None => self.clone(),
            };
            let copy = Arc::new(Mountpoint {
                root: from.entry,
                location: Some(target.clone()),
                children: Mutex::default(),
                device: from.mountpoint.device.clone(),
                unbindable: AtomicBool::new(false),
            });
            // Only the topmost mount is published. Children belong to fresh, private maps.
            if !copies.is_empty() {
                target.attach(copy.clone())?;
            }
            copies.push(copy);
        }
        if let Err(err) = self.attach(copies[0].clone()) {
            copies[0].root_location().unmount_children()?;
            return Err(err);
        }
        Ok(())
    }

    pub fn set_unbindable(&self, value: bool, recursive: bool) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        let mut pending = vec![self.mountpoint.clone()];
        while let Some(mount) = pending.pop() {
            mount.unbindable.store(value, Ordering::Release);
            if recursive {
                pending.extend(mount.children.lock().values().cloned());
            }
        }
        Ok(())
    }

    pub fn unmount(&self) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        let parent = self
            .mountpoint
            .location
            .as_ref()
            .ok_or(VfsError::ResourceBusy)?;
        if !self.mountpoint.children.lock().is_empty() {
            return Err(VfsError::ResourceBusy);
        }
        let mut siblings = parent.mountpoint.children.lock();
        let key = parent.entry.mount_key();
        if !siblings
            .get(&key)
            .is_some_and(|child| Arc::ptr_eq(child, &self.mountpoint))
        {
            return Err(VfsError::InvalidInput);
        }
        siblings.remove(&key);
        parent.entry.remove_covering();
        Ok(())
    }

    fn unmount_children(&self) -> VfsResult<()> {
        let mut pending = vec![self.mountpoint.clone()];
        let mut index = 0;
        while index < pending.len() {
            let mount = pending[index].clone();
            pending.extend(mount.children.lock().values().cloned());
            index += 1;
        }
        for child in pending.into_iter().skip(1).rev() {
            child.root_location().unmount()?;
        }
        Ok(())
    }

    pub fn unmount_all(&self) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        self.unmount_children()?;
        if self.mountpoint.is_root() {
            self.entry.as_dir()?.forget();
            Ok(())
        } else {
            self.unmount()
        }
    }
}

#[inherit_methods(from = "self.entry")]
impl Pollable for Location {
    fn poll(&self) -> IoEvents;

    fn register(&self, context: &mut Context<'_>, events: IoEvents);
}
