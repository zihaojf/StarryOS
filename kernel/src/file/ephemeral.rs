//! Pooled open descriptions for exclusive, delayed regular-file creates.
//! A descriptor owns one reference to a slot. dup, fork and in-flight I/O
//! share its cursor and the single promotion result, even across fd reuse.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use axerrno::AxResult;
use axfs::{EphemeralFile, FileFlags, InitialData};
use axfs_ng_vfs::{Location, OpenOptions};
use axsync::Mutex;

use super::File;
use crate::mm::VmBytes;

enum State {
    Pending(EphemeralFile),
    Ready(Arc<File>),
}

struct Slot {
    refs: AtomicUsize,
    generation: AtomicU64,
    // Optimistic hint only. A pinned writer must validate the cursor and
    // description under state after copying from (possibly faulting) userspace.
    room: AtomicUsize,
    state: Mutex<Option<State>>,
}

impl Slot {
    /// Replace a private or retired slot. RV64 otherwise lowers the
    /// assignment to an extra memcpy even when clearing the discriminant.
    ///
    /// # Safety
    /// The caller must have exclusive access until this returns. Only an
    /// empty slot can receive a new description.
    #[inline(always)]
    unsafe fn replace_exclusive(&self, pending: Option<EphemeralFile>) {
        let state = self.state.data_ptr();
        // SAFETY: the free bit is still clear and no other owner can access
        // the payload. Drop the old description before reuse.
        unsafe {
            if cfg!(target_arch = "riscv64") {
                match pending {
                    Some(file) => state.write(Some(State::Pending(file))),
                    None => {
                        core::ptr::drop_in_place(state);
                        state.write(None);
                    }
                }
            } else {
                *state = pending.map(State::Pending);
            }
        }
    }

    const fn new() -> Self {
        Self {
            refs: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            room: AtomicUsize::new(0),
            state: Mutex::new(None),
        }
    }
}

// Only concurrent opens consume slots. The separately budgeted inode slab
// keeps closed files until unlink or writeback. Exhaustion is a normal miss.
const WORDS: usize = 4;
const BITS: usize = usize::BITS as usize;
static FREE: [AtomicUsize; WORDS] = [const { AtomicUsize::new(usize::MAX) }; WORDS];
static SLOTS: [Slot; WORDS * BITS] = [const { Slot::new() }; WORDS * BITS];

pub(crate) struct Ephemeral(usize);

impl Clone for Ephemeral {
    fn clone(&self) -> Self {
        SLOTS[self.0].refs.fetch_add(1, Ordering::Relaxed);
        Self(self.0)
    }
}

impl Drop for Ephemeral {
    fn drop(&mut self) {
        let slot = &SLOTS[self.0];
        if slot.refs.fetch_sub(1, Ordering::AcqRel) == 1 {
            // SAFETY: every state access holds an Ephemeral reference through
            // unlock. The last AcqRel decrement observes all earlier releases,
            // and reserve cannot reuse this slot until we publish the free bit.
            let next = slot.generation.load(Ordering::Relaxed).wrapping_add(1);
            slot.generation.store(next, Ordering::Release);
            // Retire the creator ticket before dropping a promoted inode.
            unsafe { slot.replace_exclusive(None) };
            FREE[self.0 / BITS].fetch_or(1 << (self.0 % BITS), Ordering::Release);
        }
    }
}

impl Ephemeral {
    /// Drop the last local UP reference without atomic RMWs.
    /// Caller must verify `can_close_local()` and hold `SINGLE_CPU && !irqs_enabled()`.
    #[inline]
    pub(super) fn drop_irq_off(self) {
        debug_assert!(axtask::SINGLE_CPU && !axhal::asm::irqs_enabled());
        let index = self.0;
        let slot = &SLOTS[index];
        let refs = slot.refs.load(Ordering::Relaxed);
        if refs > 1 {
            core::mem::forget(self);
            slot.refs.store(refs - 1, Ordering::Relaxed);
            return;
        }
        core::mem::forget(self);
        slot.refs.store(0, Ordering::Relaxed);
        let next = slot.generation.load(Ordering::Relaxed).wrapping_add(1);
        slot.generation.store(next, Ordering::Relaxed);
        // SAFETY: last reference on UP with IRQs disabled.
        unsafe { slot.replace_exclusive(None) };
        let free = &FREE[index / BITS];
        let mask = free.load(Ordering::Relaxed);
        free.store(mask | (1 << (index % BITS)), Ordering::Relaxed);
    }

    pub(super) fn can_close_local(&self) -> bool {
        let slot = &SLOTS[self.0];
        if slot.refs.load(Ordering::Relaxed) > 1 {
            return true;
        }
        // Only one reference remains, held by the UP descriptor table.
        // Never drop a promoted inode or the final parent under this guard.
        matches!(unsafe { &*slot.state.data_ptr() }, Some(State::Pending(file)) if file.parent_is_shared())
    }

    fn reserve() -> Option<Self> {
        for (word, free) in FREE.iter().enumerate() {
            let mut mask = free.load(Ordering::Relaxed);
            while mask != 0 {
                let next = mask & (mask - 1);
                match free.compare_exchange_weak(mask, next, Ordering::Acquire, Ordering::Relaxed) {
                    Ok(_) => {
                        let index = word * BITS + mask.trailing_zeros() as usize;
                        SLOTS[index].refs.store(1, Ordering::Relaxed);
                        return Some(Self(index));
                    }
                    Err(current) => mask = current,
                }
            }
        }
        None
    }

    #[inline]
    fn reserve_irq_off() -> Option<Self> {
        debug_assert!(axtask::SINGLE_CPU && !axhal::asm::irqs_enabled());
        for (word, free) in FREE.iter().enumerate() {
            let mask = free.load(Ordering::Relaxed);
            if mask != 0 {
                free.store(mask & (mask - 1), Ordering::Relaxed);
                let index = word * BITS + mask.trailing_zeros() as usize;
                SLOTS[index].refs.store(1, Ordering::Relaxed);
                return Some(Self(index));
            }
        }
        None
    }

    #[inline]
    pub(crate) fn has_free_slot() -> bool {
        FREE.iter().any(|free| free.load(Ordering::Relaxed) != 0)
    }

    #[inline]
    pub(crate) fn from_burst_irq_off(
        parent: Location,
        name: axfs_ng_vfs::FileName,
        id: u32,
        flags: FileFlags,
        offset: usize,
        attach: impl FnOnce(&'static AtomicU64),
    ) -> Self {
        let handle = Self::reserve_irq_off().expect("prechecked free ephemeral slot");
        let slot = &SLOTS[handle.0];
        attach(&slot.generation);
        let file = EphemeralFile::from_burst(parent, name, id, flags, offset);
        slot.room.store(file.write_room(), Ordering::Relaxed);
        // SAFETY: reserve acquired this empty slot exclusively.
        unsafe { slot.state.data_ptr().write(Some(State::Pending(file))) };
        handle
    }

    #[inline]
    pub(crate) fn try_create_irq_off(
        parent: Location, name: axfs_ng_vfs::NameKey<'_>, mode: axfs_ng_vfs::NodePermission, gid: u32,
        flags: FileFlags,
    ) -> Option<Self> {
        let handle = Self::reserve_irq_off()?;
        let slot = &SLOTS[handle.0];
        let Some(file) = EphemeralFile::try_create_irq_off(
            parent, name, mode, gid, flags, &slot.generation,
        ) else {
            // No ticket escaped and the slot is still empty. Undo reserve
            // without retiring a generation for an unpublished description.
            let index = handle.0;
            core::mem::forget(handle);
            slot.refs.store(0, Ordering::Relaxed);
            let free = &FREE[index / BITS];
            let mask = free.load(Ordering::Relaxed);
            free.store(mask | (1 << (index % BITS)), Ordering::Relaxed);
            return None;
        };
        slot.room.store(file.write_room(), Ordering::Relaxed);
        // SAFETY: reserve acquired this empty slot exclusively. Write directly
        // into the empty `Option<State>` without an extra intermediate `Option`.
        unsafe { slot.state.data_ptr().write(Some(State::Pending(file))) };
        Some(handle)
    }

    pub(crate) fn create(
        parent: Location, name: &str, options: &OpenOptions, flags: FileFlags,
    ) -> AxResult<Result<Self, Location>> {
        let Some(handle) = Self::reserve() else { return Ok(Err(parent)) };
        let slot = &SLOTS[handle.0];
        let file = match EphemeralFile::create(parent, name, options, flags, &slot.generation)? {
            Ok(file) => file,
            Err(parent) => return Ok(Err(parent)),
        };
        slot.room.store(file.write_room(), Ordering::Relaxed);
        // SAFETY: reserve acquired the free bit. The new handle is still
        // private and the filesystem only has a generation ticket.
        unsafe { slot.replace_exclusive(Some(file)) };
        Ok(Ok(handle))
    }

    fn promote(&self, state: &mut Option<State>) -> Arc<File> {
        if let Some(State::Ready(file)) = state {
            return file.clone();
        }
        let Some(State::Pending(file)) = state.take() else { unreachable!() };
        SLOTS[self.0].room.store(0, Ordering::Relaxed);
        let file = Arc::new(File::new(file.promote()));
        *state = Some(State::Ready(file.clone()));
        file
    }

    pub(super) fn file(&self) -> Arc<File> {
        self.promote(&mut SLOTS[self.0].state.lock())
    }

    /// Return a cloned `Arc<File>` if this slot is already promoted (`Ready`),
    /// singly owned, and unlocked. Never promotes or blocks.
    #[inline]
    pub(crate) fn try_ready_file_irq_off(&self) -> Option<Arc<File>> {
        debug_assert!(axtask::SINGLE_CPU && !axhal::asm::irqs_enabled());
        let slot = &SLOTS[self.0];
        if slot.refs.load(Ordering::Relaxed) != 1 || slot.state.is_locked() {
            return None;
        }
        // SAFETY: UP with IRQs disabled, singly owned slot, and state is unlocked.
        match unsafe { &*slot.state.data_ptr() } {
            Some(State::Ready(file)) => Some(file.clone()),
            _ => None,
        }
    }

    /// Complete a bounded write without promoting the slot or sleeping.
    /// Only resident user accesses with exception fixups are allowed here.
    #[inline]
    pub(crate) fn try_write_irq_off(
        &self,
        ready: impl FnOnce(&File) -> Option<usize>,
        pending: impl FnOnce(usize) -> Option<usize>,
    ) -> Option<usize> {
        debug_assert!(axtask::SINGLE_CPU && !axhal::asm::irqs_enabled());
        let slot = &SLOTS[self.0];
        // A waiter would own another reference. Unlocking a singly owned
        // slot cannot wake a task while the descriptor is borrowed.
        if slot.refs.load(Ordering::Relaxed) != 1 || slot.state.is_locked() {
            return None;
        }
        // SAFETY: UP with IRQs disabled, singly owned slot, and state is unlocked.
        match unsafe { &mut *slot.state.data_ptr() }.as_mut()? {
            State::Ready(file) => ready(file),
            State::Pending(file) => {
                let n = pending(file.write_room())?;
                if !unsafe { file.try_commit_zeroes_irq_off(n) } {
                    return None;
                }
                slot.room.store(file.write_room(), Ordering::Relaxed);
                Some(n)
            }
        }
    }

    pub(super) fn write(&self, src: &mut VmBytes) -> AxResult<usize> {
        let slot = &SLOTS[self.0];
        let room = slot.room.load(Ordering::Relaxed);
        // No descriptor, slot or filesystem lock may span a user fault.
        let data = if let Some(len) = src.take_zeroes(room) {
            // Keep the verified run as a scalar until there is a reason
            // to materialize it. On a miss the cursor was already consumed,
            // so fall back with the captured bytes, never a second user read.
            if let Some(mut state) = slot.state.try_lock()
                && let Some(State::Pending(file)) = &mut *state
                && file.write_room() == room
                && file.try_commit_zeroes(len)
            {
                slot.room.store(file.write_room(), Ordering::Relaxed);
                return Ok(len);
            }
            InitialData::Zero(len)
        } else {
            let Some(data) = EphemeralFile::prepare_write(src, room)? else {
                return self.file().inner().write(src);
            };
            data
        };
        let mut state = slot.state.lock();
        let data = match &mut *state {
            Some(State::Pending(file)) if file.write_room() == room => {
                match file.commit_write(data) {
                    Ok(n) => {
                        slot.room.store(file.write_room(), Ordering::Relaxed);
                        return Ok(n);
                    }
                    Err(data) => data,
                }
            }
            _ => data,
        };
        // A sibling changed the cursor or observed the inode. Replay the
        // captured prefix exactly once using the current shared description.
        let file = self.promote(&mut state);
        drop(state);
        file.inner().replay_write(data)
    }
}
