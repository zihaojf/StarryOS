//! Futex implementation.

use alloc::{
    collections::{btree_map::BTreeMap, vec_deque::VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    ops::Deref,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use axerrno::{AxError, AxResult};
use axsync::Mutex;
use axtask::{
    WeakAxTaskRef, current,
    future::{self, block_on, interruptible},
};
use event_listener::Event;
use hashbrown::HashMap;
use kspin::SpinNoIrq;
use memory_addr::VirtAddr;

use crate::{
    mm::{AddrSpace, Backend, SharedPages},
    task::AsThread,
};

enum WaiterEntry {
    Direct {
        task: WeakAxTaskRef,
        seq: u64,
        bitset: u32,
    },
    Event(Weak<Event>, u32),
}

impl WaiterEntry {
    #[inline]
    fn bitset(&self) -> u32 {
        match self {
            Self::Direct { bitset, .. } | Self::Event(_, bitset) => *bitset,
        }
    }

    #[inline]
    fn is_live(&self) -> bool {
        match self {
            Self::Direct { task, .. } => task.strong_count() != 0,
            Self::Event(event, _) => event.strong_count() != 0,
        }
    }
}

/// Wait queue used by futex.
#[derive(Default)]
pub struct WaitQueue {
    queue: SpinNoIrq<VecDeque<WaiterEntry>>,
    waiter_count: AtomicUsize,
}
impl WaitQueue {
    /// Creates a new `WaitQueue`.
    pub fn new() -> Self {
        Self::default()
    }

    // Normal departures remove their own entry. A cancelled requeued waiter
    // can leave a weak reference in its destination. Collect those at growth
    // boundaries instead of walking every live waiter on each enqueue.
    fn enqueue(&self, queue: &mut VecDeque<WaiterEntry>, waiter: WaiterEntry) {
        if !queue.is_empty() && queue.len() == queue.capacity() {
            queue.retain(WaiterEntry::is_live);
        }
        queue.push_back(waiter);
        self.waiter_count.store(queue.len(), Ordering::Release);
    }

    /// Waits if the condition is met, until an optional absolute wall-clock deadline.
    ///
    /// Returns `false` if the condition is not met and no actual waiting
    /// occurs.
    pub fn wait_if(
        &self,
        bitset: u32,
        deadline: Option<Duration>,
        condition: impl FnOnce() -> bool,
    ) -> AxResult<bool> {
        if deadline.is_none() {
            let mut cond_ok = true;
            let mut interrupted = false;
            let mut seq = 0;
            let parked = axtask::park_with(&self.queue, |curr, queue| {
                if !condition() {
                    cond_ok = false;
                    return false;
                }
                if curr.take_interrupt() {
                    interrupted = true;
                    return false;
                }
                seq = curr.begin_park();
                self.enqueue(
                    queue,
                    WaiterEntry::Direct {
                        task: curr.weak_ref(),
                        seq,
                        bitset,
                    },
                );
                true
            });
            if !cond_ok {
                return Ok(false);
            }
            if interrupted {
                return Err(AxError::Interrupted);
            }
            let curr = current();
            if !parked || (!curr.is_park_woken(seq) && curr.cancel_park(seq)) {
                {
                    let mut queue = self.queue.lock();
                    let curr_ptr = Arc::as_ptr(&curr);
                    let is_self = |entry: &WaiterEntry| {
                        matches!(entry, WaiterEntry::Direct { task, seq: s, .. }
                            if *s == seq && task.as_ptr() == curr_ptr)
                    };
                    if queue.front().is_some_and(is_self) {
                        queue.pop_front();
                    } else if queue.back().is_some_and(is_self) {
                        queue.pop_back();
                    } else if let Some(i) = queue.iter().position(is_self) {
                        queue.remove(i);
                    }
                    self.waiter_count.store(queue.len(), Ordering::Release);
                }
                if curr.take_interrupt() {
                    return Err(AxError::Interrupted);
                }
            }
            return Ok(true);
        }

        let event = Arc::new(Event::new());
        let listener = {
            let mut queue = self.queue.lock();
            if !condition() {
                return Ok(false);
            }
            // Register before releasing the lock so an early wake is retained.
            let listener = event.listen();
            self.enqueue(&mut queue, WaiterEntry::Event(Arc::downgrade(&event), bitset));
            listener
        };
        let res = block_on(interruptible(future::timeout_at(deadline, listener)));
        if res.is_err() || res.as_ref().is_ok_and(|inner| inner.is_err()) {
            let mut queue = self.queue.lock();
            let weak_ptr = Arc::as_ptr(&event);
            queue.retain(|entry| {
                !matches!(entry, WaiterEntry::Event(w, _) if Weak::as_ptr(w) == weak_ptr)
                    && entry.is_live()
            });
            self.waiter_count.store(queue.len(), Ordering::Release);
        }
        res??;
        Ok(true)
    }

    /// Wakes up at most `count` tasks whose bitset intersects with the given
    /// bitmask.
    pub fn wake(&self, count: usize, mask: u32) -> usize {
        if count == 0 || self.is_empty() {
            return 0;
        }
        let mut queue = self.queue.lock();
        // The usual mutex unlock and clear_child_tid wake one untimed
        // waiter. Transfer its task reference straight to the run queue
        // without scanning the other waiters or preparing a wake batch.
        if count == 1 || queue.len() == 1 {
            while let Some(WaiterEntry::Direct { task, seq, bitset }) = queue.front()
                && bitset & mask != 0
            {
                let ready = task.upgrade().filter(|task| task.complete_park(*seq));
                queue.pop_front();
                if let Some(task) = ready {
                    self.waiter_count.store(queue.len(), Ordering::Release);
                    drop(queue);
                    axtask::unblock_owned_task(task);
                    return 1;
                }
            }
        }
        let mut to_unblock = [const { None }; 8];
        let mut overflow = Vec::new();
        let mut inline_len = 0;
        let mut woke = 0;
        while woke < count {
            let Some(WaiterEntry::Direct { task, seq, bitset }) = queue.front() else {
                break;
            };
            if bitset & mask == 0 {
                break;
            }
            let ready = task.upgrade().filter(|task| task.complete_park(*seq));
            queue.pop_front();
            if let Some(task) = ready {
                woke += 1;
                if inline_len < to_unblock.len() {
                    to_unblock[inline_len] = Some(task);
                    inline_len += 1;
                } else {
                    overflow.push(task);
                }
            }
        }
        if woke < count && !queue.is_empty() {
            queue.retain(|entry| {
                if woke >= count || (entry.bitset() & mask) == 0 {
                    return entry.is_live();
                }
                match entry {
                    WaiterEntry::Direct { task, seq, .. } => {
                        let Some(task) = task.upgrade() else {
                            return false;
                        };
                        if task.complete_park(*seq) {
                            woke += 1;
                            if inline_len < to_unblock.len() {
                                to_unblock[inline_len] = Some(task);
                                inline_len += 1;
                            } else {
                                overflow.push(task);
                            }
                        }
                        false
                    }
                    WaiterEntry::Event(event, _) => {
                        let Some(event) = event.upgrade() else {
                            return false;
                        };
                        woke += event.notify(1);
                        false
                    }
                }
            });
        }
        self.waiter_count.store(queue.len(), Ordering::Release);
        drop(queue);
        for slot in &mut to_unblock[..inline_len] {
            if let Some(task) = slot.take() {
                axtask::unblock_owned_task(task);
            }
        }
        for task in overflow {
            axtask::unblock_owned_task(task);
        }
        woke
    }

    /// Checks if the wait queue is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.waiter_count.load(Ordering::Acquire) == 0
    }

    /// Requeue at most `count` tasks to the target wait queue.
    pub fn requeue(&self, mut count: usize, target: &WaitQueue) -> usize {
        let tasks: Vec<_> = {
            let mut wq = self.queue.lock();
            wq.retain(WaiterEntry::is_live);
            count = count.min(wq.len());
            let drained: Vec<_> = wq.drain(..count).collect();
            self.waiter_count.store(wq.len(), Ordering::Release);
            drained
        };
        if !tasks.is_empty() {
            let mut wq = target.queue.lock();
            wq.extend(tasks);
            target.waiter_count.store(wq.len(), Ordering::Release);
        }
        count
    }
}

/// A key that uniquely identifies a futex in the system.
pub enum FutexKey {
    /// A futex that is private to the current process.
    Private {
        /// The memory address of the futex.
        address: usize,
    },

    /// A futex in a shared memory region.
    Shared {
        /// The offset of the futex within the shared memory region.
        offset: usize,
        /// The shared memory region.
        region: Result<Weak<SharedPages>, Weak<()>>,
    },
}

impl FutexKey {
    /// Creates a new `FutexKey`.
    pub fn new(aspace: &AddrSpace, address: usize) -> Self {
        if let Some(area) = aspace.find_area(VirtAddr::from_usize(address)) {
            match area.backend() {
                Backend::Shared(backend) => {
                    return Self::Shared {
                        offset: address - area.start().as_usize(),
                        region: Ok(Arc::downgrade(backend.pages())),
                    };
                }
                Backend::File(file) => {
                    return Self::Shared {
                        offset: address - area.start().as_usize(),
                        region: Err(file.futex_handle()),
                    };
                }
                _ => {}
            }
        }
        Self::Private { address }
    }

    /// Shortcut to create a `FutexKey` for the current task's address space.
    pub fn new_current(address: usize) -> Self {
        Self::new(&current().as_thread().proc_data.memory().aspace.lock(), address)
    }

    fn as_usize(&self) -> usize {
        match self {
            FutexKey::Private { address } => *address,
            FutexKey::Shared { offset, .. } => *offset,
        }
    }
}

/// The futex entry structure
pub struct FutexEntry {
    /// The wait queue associated with this futex.
    pub wq: WaitQueue,

    /// Used by robust list, indicates if the owner of this futex is dead.
    pub owner_dead: AtomicBool,
}

impl FutexEntry {
    fn new() -> Self {
        Self {
            wq: WaitQueue::new(),
            owner_dead: AtomicBool::new(false),
        }
    }
}

/// A table mapping memory addresses to futex wait queues.
#[derive(Default)]
pub struct FutexTable {
    map: SpinNoIrq<HashMap<usize, Arc<FutexEntry>>>,
    len: AtomicUsize,
}

impl FutexTable {
    /// Creates a new `FutexTable`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks if the futex table is empty.
    pub fn is_empty(&self) -> bool {
        self.len.load(Ordering::Acquire) == 0 && self.map.lock().is_empty()
    }

    /// No queue mutation while UP IRQs and preemption are excluded. Do
    /// not clone an entry or perform lazy garbage collection on a miss.
    #[inline]
    pub(crate) fn wake_irq_off(
        &self, addr: usize, count: usize, guard: &kernel_guard::NoPreemptIrqSave,
    ) -> usize {
        if self.len.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        // SAFETY: called on syscall entry with no map guard held.
        // Drop the map borrow before calling wake() so unblock_owned_task runs cleanly.
        let entry = unsafe {
            self.map.with_irq_guard(guard, |map| match map.get(&addr) {
                Some(entry) if !entry.wq.is_empty() => Some(entry.clone()),
                _ => None,
            })
        };
        match entry {
            Some(entry) => entry.wq.wake(count, u32::MAX),
            None => 0,
        }
    }

    /// Gets the wait queue associated with a raw key address, without allocating
    /// or converting a `FutexKey`.
    #[inline]
    pub fn get_addr(&self, key: usize) -> Option<FutexGuard<'_>> {
        if self.len.load(Ordering::Acquire) == 0 {
            return None;
        }
        let entry = self.map.lock().get(&key).cloned()?;
        Some(FutexGuard {
            table: self,
            key,
            inner: entry,
        })
    }

    /// Gets the wait queue associated with the given address.
    #[inline]
    pub fn get(&self, key: &FutexKey) -> Option<FutexGuard<'_>> {
        self.get_addr(key.as_usize())
    }

    /// Gets the wait queue associated with a raw key address, or inserts a new
    /// one if it doesn't exist.
    #[inline]
    pub fn get_or_insert_addr(&self, key: usize) -> FutexGuard<'_> {
        let mut table = self.map.lock();
        let entry = table
            .entry(key)
            .or_insert_with(|| Arc::new(FutexEntry::new()))
            .clone();
        self.len.store(table.len(), Ordering::Release);
        FutexGuard {
            table: self,
            key,
            inner: entry,
        }
    }

    /// Gets the wait queue associated with the given address, or inserts a
    /// new one if it doesn't exist.
    #[inline]
    pub fn get_or_insert(&self, key: &FutexKey) -> FutexGuard<'_> {
        self.get_or_insert_addr(key.as_usize())
    }
}

#[doc(hidden)]
pub struct FutexGuard<'a> {
    table: &'a FutexTable,
    key: usize,
    inner: Arc<FutexEntry>,
}

impl Deref for FutexGuard<'_> {
    type Target = Arc<FutexEntry>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Drop for FutexGuard<'_> {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) <= 2
            && self.inner.wq.is_empty()
            && (self.table.len.load(Ordering::Relaxed) > 64
                || self.inner.owner_dead.load(Ordering::Relaxed))
        {
            let mut table = self.table.map.lock();
            // Lookups clone the entry under this same lock. Keep its identity
            // stable until the last caller and any requeued waiters are gone.
            if Arc::strong_count(&self.inner) == 2 && self.inner.wq.is_empty() {
                table.remove(&self.key);
                self.table.len.store(table.len(), Ordering::Release);
            }
        }
    }
}

struct FutexTables {
    map: BTreeMap<usize, Arc<FutexTable>>,
    operations: usize,
}
static SHARED_FUTEX_TABLES_NONEMPTY: AtomicBool = AtomicBool::new(false);

impl FutexTables {
    const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            operations: 0,
        }
    }

    fn get_or_insert(&mut self, key: usize) -> Arc<FutexTable> {
        self.operations += 1;
        if self.operations == 100 {
            self.operations = 0;
            self.map
                .retain(|_, table| Arc::strong_count(table) > 1 || !table.is_empty());
        }
        let entry = self
            .map
            .entry(key)
            .or_insert_with(|| Arc::new(FutexTable::new()))
            .clone();
        SHARED_FUTEX_TABLES_NONEMPTY.store(!self.map.is_empty(), Ordering::Release);
        entry
    }
}

static SHARED_FUTEX_TABLES: Mutex<FutexTables> = Mutex::new(FutexTables::new());

/// Returns whether any shared (cross-process) futex tables currently exist.
#[inline]
pub fn has_shared_futex_tables() -> bool {
    SHARED_FUTEX_TABLES_NONEMPTY.load(Ordering::Acquire)
}

/// Returns the futex table for the given key.
pub fn futex_table_for(key: &FutexKey) -> Arc<FutexTable> {
    match key {
        FutexKey::Private { .. } => current().as_thread().proc_data.memory.read().futex_table.clone(),
        FutexKey::Shared { region, .. } => {
            let ptr = match region {
                Ok(pages) => Weak::as_ptr(pages) as usize,
                Err(key) => Weak::as_ptr(key) as usize,
            };
            SHARED_FUTEX_TABLES.lock().get_or_insert(ptr)
        }
    }
}
