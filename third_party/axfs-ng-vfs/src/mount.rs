use alloc::{string::String, sync::Arc, vec, vec::Vec};
use core::{
    sync::atomic::{AtomicU64, Ordering},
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
    source: String,
    root: DirEntry,
}

impl Drop for Device {
    fn drop(&mut self) {
        if let Ok(dir) = self.root.as_dir() {
            dir.forget();
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum PropagationType {
    Shared,
    Slave,
    Private,
    Unbindable,
}

// A shared slave both receives from its master and forwards to its peers.
#[derive(Clone, Copy, Debug, Default)]
struct Propagation {
    peer_group: u64,
    master: u64,
    unbindable: bool,
}

impl Propagation {
    fn make_shared(&mut self) {
        static NEXT_GROUP: AtomicU64 = AtomicU64::new(1);
        if self.peer_group == 0 {
            self.peer_group = NEXT_GROUP.fetch_add(1, Ordering::Relaxed);
        }
        self.unbindable = false;
    }
}

#[derive(Debug)]
pub struct Mountpoint {
    /// Root dir entry in the mountpoint.
    root: DirEntry,
    /// Location in the parent mountpoint.
    location: Mutex<Option<Location>>,
    name: String,
    /// Children of the mountpoint.
    children: Mutex<HashMap<usize, Arc<Self>>>,
    /// Device ID
    device: Arc<Device>,
    propagation: Mutex<Propagation>,
}

impl Mountpoint {
    pub fn new(fs: &Filesystem, location_in_parent: Option<Location>) -> Arc<Self> {
        Self::with_source(fs, location_in_parent, fs.name())
    }

    fn with_source(
        fs: &Filesystem,
        location_in_parent: Option<Location>,
        source: &str,
    ) -> Arc<Self> {
        static DEVICE_COUNTER: AtomicU64 = AtomicU64::new(1);

        let root = fs.root_dir();
        Arc::new(Self {
            root: root.clone(),
            name: String::from(location_in_parent.as_ref().map_or("", Location::name)),
            location: Mutex::new(location_in_parent),
            children: Mutex::default(),
            device: Arc::new(Device {
                id: DEVICE_COUNTER.fetch_add(1, Ordering::Relaxed),
                source: String::from(source),
                root,
            }),
            propagation: Mutex::default(),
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
        self.location.lock().clone()
    }

    pub fn is_root(&self) -> bool {
        self.location.lock().is_none()
    }

    pub fn subtree(self: &Arc<Self>) -> Vec<Arc<Self>> {
        let mut nodes = vec![self.clone()];
        let mut i = 0;
        while i < nodes.len() {
            let parent = nodes[i].clone();
            nodes.extend(parent.children.lock().values().cloned());
            i += 1;
        }
        nodes
    }

    fn namespace_root(self: &Arc<Self>) -> Arc<Self> {
        let mut root = self.clone();
        while let Some(parent) = root.location() {
            root = parent.mountpoint;
        }
        root
    }

    // Slaves of a disappearing peer group fall back to its own master.
    fn leave_group(self: &Arc<Self>, old: Propagation) -> bool {
        if old.peer_group == 0 {
            return false;
        }
        let mounts = self.namespace_root().subtree();
        if mounts
            .iter()
            .any(|m| !Arc::ptr_eq(m, self) && m.propagation.lock().peer_group == old.peer_group)
        {
            return true;
        }
        for mount in mounts {
            let mut state = mount.propagation.lock();
            if state.master == old.peer_group {
                state.master = old.master;
            }
        }
        false
    }

    pub fn source(&self) -> &str {
        &self.device.source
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

    pub fn name(&self) -> &str {
        if self.is_root_of_mount() {
            &self.mountpoint.name
        } else {
            self.entry.name()
        }
    }

    pub fn parent(&self) -> Option<Self> {
        let mut loc = self.clone();
        while loc.is_root_of_mount() {
            loc = loc.mountpoint.location()?;
        }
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
        // The entry pins its immutable parent chain only as far as this
        // mount's root, which may itself be a subdirectory (bind mount).
        let mut names = smallvec::SmallVec::<[&str; 8]>::new();
        let mut entry = &self.entry;
        let mut capacity = 1;
        while !entry.ptr_eq(&self.mountpoint.root) {
            let Some(parent) = entry.parent_ref() else { break };
            let name = entry.name();
            capacity += name.len() + 1;
            names.push(name);
            entry = parent;
        }

        // Mount locations can change. Follow them under their usual locks
        // and keep the snapshots owned, just as in Location::parent.
        let mut prefix = Vec::new();
        if entry.ptr_eq(&self.mountpoint.root) {
            let mut cur = self.mountpoint.root_location();
            while let Some(parent) = cur.parent() {
                capacity += cur.name().len() + 1;
                prefix.push(cur);
                cur = parent;
            }
        }
        let mut path = PathBuf::from(String::with_capacity(capacity));
        path.push("/");
        for loc in prefix.iter().rev() {
            path.push(loc.name());
        }
        for &name in names.iter().rev() {
            path.push(name);
        }
        Ok(path)
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mountpoint, &other.mountpoint) && self.entry.ptr_eq(&other.entry)
    }

    /// Conservative fast-path check without locking the child mount table.
    pub fn may_be_mountpoint(&self) -> bool {
        self.entry.covered()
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

    /// Look up an ordinary component, reusing the owned parent mount.
    /// A miss, a mount crossing or a link to follow requires full resolution.
    #[inline]
    pub fn into_cached_child(self, name: &str, follow: bool) -> VfsResult<Option<Self>> {
        if let Some(entry) = self.entry.as_dir()?.lookup_cache(name)
            && (!follow || entry.node_type() != NodeType::Symlink)
            && !entry.covered()
        {
            return Ok(Some(Self::new(self.mountpoint, entry)));
        }
        Ok(None)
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

    #[inline]
    pub fn try_unlink_ephemeral_leaf(&self, name: &str) -> Option<VfsResult<()>> {
        self.entry.as_dir().ok()?.try_unlink_ephemeral_leaf(name)
    }

    #[inline]
    pub unsafe fn try_unlink_ephemeral_leaf_irq_off(&self, name: &str) -> Option<VfsResult<()>> {
        unsafe { self.entry.as_dir().ok()?.try_unlink_ephemeral_leaf_irq_off(name) }
    }

    pub fn try_unlink_ephemeral(&self, name: &str) -> Option<VfsResult<()>> {
        self.entry.as_dir().ok()?.try_unlink_ephemeral(name)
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
        self.mount_from(fs, fs.name())
    }

    pub fn mount_from(&self, fs: &Filesystem, source: &str) -> VfsResult<Arc<Mountpoint>> {
        self.check_is_dir()?;
        self.publish(Mountpoint::with_source(fs, Some(self.clone()), source))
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
        if source.mountpoint.propagation.lock().unbindable {
            return Err(VfsError::InvalidInput);
        }
        let root = self.copy_tree(source, recursive, |state| state)?;
        self.publish(root)?;
        Ok(())
    }

    // A route refers to an earlier replica. A peer preserves its group;
    // crossing a master/slave edge starts a new, one-way propagation domain.
    fn routes(&self) -> VfsResult<Vec<(Self, usize, bool)>> {
        let group = self.mountpoint.propagation.lock().peer_group;
        let mut routes = vec![(self.clone(), 0, false)];
        if group == 0 {
            return Ok(routes);
        }
        let mounts = self.mountpoint.namespace_root().subtree();
        let mut groups = vec![(group, 0)];
        let mut seen = hashbrown::HashSet::new();
        seen.insert(group);
        let mut i = 0;
        while i < groups.len() {
            let (group, upstream) = groups[i];
            for mount in &mounts {
                if Arc::ptr_eq(mount, &routes[upstream].0.mountpoint) {
                    continue;
                }
                let state = *mount.propagation.lock();
                if state.peer_group != group && state.master != group {
                    continue;
                }
                if !mount.root.is_ancestor_of(&self.entry)? {
                    continue;
                }
                let slave = state.peer_group != group;
                if slave && state.peer_group != 0 {
                    if !seen.insert(state.peer_group) {
                        continue;
                    }
                    groups.push((state.peer_group, routes.len()));
                }
                routes.push((
                    Self::new(mount.clone(), self.entry.clone()),
                    upstream,
                    slave,
                ));
            }
            i += 1;
        }
        Ok(routes)
    }

    fn publish(&self, root: Arc<Mountpoint>) -> VfsResult<Arc<Mountpoint>> {
        let routes = self.routes()?;
        if self.mountpoint.propagation.lock().peer_group != 0 {
            for mount in root.subtree() {
                mount.propagation.lock().make_shared();
            }
        }
        let mut copies = vec![root.clone()];
        if self.is_mountpoint() {
            root.root_location().unmount_children()?;
            return Err(VfsError::ResourceBusy);
        }
        for (target, upstream, slave) in routes.iter().skip(1) {
            let shared = target.mountpoint.propagation.lock().peer_group != 0;
            let copy =
                target.copy_tree(&copies[*upstream].root_location(), true, |mut state| {
                    if *slave {
                        state.master = state.peer_group;
                        state.peer_group = 0;
                        if shared {
                            state.make_shared();
                        }
                    }
                    state
                })?;
            copies.push(copy);
        }
        for ((target, ..), copy) in routes.into_iter().zip(copies) {
            // A propagated event is inserted beneath an existing overmount.
            // Existing handles keep the same mount; only its parent changes.
            let top = copy.root_location().resolve_mountpoint();
            let mut children = target.mountpoint.children.lock();
            if let Some(upper) = children.insert(target.entry.mount_key(), copy) {
                *upper.location.lock() = Some(top.clone());
                top.mountpoint
                    .children
                    .lock()
                    .insert(top.entry.mount_key(), upper);
                top.entry.add_covering();
            } else {
                target.entry.add_covering();
            }
        }
        Ok(root)
    }

    fn copy_tree(
        &self,
        source: &Self,
        recursive: bool,
        map: impl Fn(Propagation) -> Propagation,
    ) -> VfsResult<Arc<Mountpoint>> {
        // Snapshot the tree before attaching anything: the target may be in the source.
        let mut plan = vec![(source.clone(), None)];
        if recursive {
            let mut index = 0;
            while index < plan.len() {
                let from = plan[index].0.clone();
                for child in from.mountpoint.children.lock().values() {
                    let covered = child.location().unwrap();
                    if !child.propagation.lock().unbindable
                        && from.entry.is_ancestor_of(&covered.entry)?
                    {
                        plan.push((child.root_location(), Some((index, covered.entry.clone()))));
                    }
                }
                index += 1;
            }
        }
        let mut copies: Vec<Arc<Mountpoint>> = Vec::with_capacity(plan.len());
        for (from, parent) in plan {
            let target = match parent {
                Some((index, entry)) => Self::new(copies[index].clone(), entry),
                None => self.clone(),
            };
            let copy = Arc::new(Mountpoint {
                root: from.entry,
                name: String::from(target.name()),
                location: Mutex::new(Some(target.clone())),
                children: Mutex::default(),
                device: from.mountpoint.device.clone(),
                propagation: Mutex::new(map(*from.mountpoint.propagation.lock())),
            });
            // Only the topmost mount is published. Children belong to fresh, private maps.
            if !copies.is_empty() {
                target.attach(copy.clone())?;
            }
            copies.push(copy);
        }
        Ok(copies.swap_remove(0))
    }

    pub fn set_propagation(&self, kind: PropagationType, recursive: bool) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        let mounts = if recursive {
            self.mountpoint.subtree()
        } else {
            vec![self.mountpoint.clone()]
        };
        for mount in mounts {
            let old = *mount.propagation.lock();
            match kind {
                PropagationType::Shared => mount.propagation.lock().make_shared(),
                PropagationType::Slave if old.peer_group == 0 => {}
                PropagationType::Slave => {
                    let master = if mount.leave_group(old) {
                        old.peer_group
                    } else {
                        old.master
                    };
                    *mount.propagation.lock() = Propagation {
                        master,
                        ..Default::default()
                    };
                }
                PropagationType::Private | PropagationType::Unbindable => {
                    mount.leave_group(old);
                    *mount.propagation.lock() = Propagation {
                        unbindable: matches!(kind, PropagationType::Unbindable),
                        ..Default::default()
                    };
                }
            }
        }
        Ok(())
    }

    /// Flush each mounted filesystem without holding a child-list lock across I/O.
    pub fn flush_tree(&self) -> VfsResult<()> {
        let mut result = Ok(());
        for mount in self.mountpoint.subtree() {
            result = result.and(mount.root_location().filesystem().flush());
        }
        result
    }

    pub fn unmount(&self) -> VfsResult<()> {
        if !self.is_root_of_mount() || !self.mountpoint.children.lock().is_empty() {
            return Err(if self.is_root_of_mount() {
                VfsError::ResourceBusy
            } else {
                VfsError::InvalidInput
            });
        }
        let parent = self.mountpoint.location().ok_or(VfsError::ResourceBusy)?;
        let routes = parent.routes()?;
        let replicas: Vec<_> = routes
            .into_iter()
            .skip(1)
            .filter_map(|(target, ..)| {
                let child = target
                    .mountpoint
                    .children
                    .lock()
                    .get(&target.entry.mount_key())
                    .cloned()?;
                Some((target, child))
            })
            .collect();
        self.detach()?;
        for (target, child) in replicas {
            let root_key = child.root.mount_key();
            let mut children = child.children.lock();
            if children.len() == 1 && children.contains_key(&root_key) {
                // Uncover the replica without unmounting an independent layer above it.
                let upper = children.remove(&root_key).unwrap();
                child.root.remove_covering();
                drop(children);
                child.root_location().detach()?;
                *upper.location.lock() = Some(target.clone());
                target.attach(upper)?;
            } else if children.is_empty() {
                drop(children);
                child.root_location().detach()?;
            }
        }
        Ok(())
    }

    fn detach(&self) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        let parent = self.mountpoint.location().ok_or(VfsError::ResourceBusy)?;
        if !self.mountpoint.children.lock().is_empty() {
            return Err(VfsError::ResourceBusy);
        }
        self.filesystem().flush()?;
        let old = *self.mountpoint.propagation.lock();
        self.mountpoint.leave_group(old);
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
        for child in self.mountpoint.subtree().into_iter().skip(1).rev() {
            child.root_location().detach()?;
        }
        Ok(())
    }

    pub fn unmount_all(&self) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        self.unmount_children()?;
        if self.mountpoint.is_root() {
            self.filesystem().flush()?;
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
