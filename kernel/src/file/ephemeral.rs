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
            unsafe { *slot.state.data_ptr() = None };
            FREE[self.0 / BITS].fetch_or(1 << (self.0 % BITS), Ordering::Release);
        }
    }
}

impl Ephemeral {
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
        unsafe { *slot.state.data_ptr() = Some(State::Pending(file)) };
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

    pub(super) fn write(&self, src: &mut VmBytes) -> AxResult<usize> {
        let slot = &SLOTS[self.0];
        let room = slot.room.load(Ordering::Relaxed);
        // No descriptor, slot or filesystem lock may span a user fault.
        let data = if let Some(len) = src.take_zeroes(room) {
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
