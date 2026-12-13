use alloc::vec::Vec;

use axerrno::{AxError, AxResult};
use bitmaps::{BitOps, Bitmap};

use super::FileDescriptor;
use crate::task::AX_FILE_LIMIT;

#[derive(Clone, Default)]
pub struct FileTable {
    slots: Vec<Option<FileDescriptor>>,
    // All fds below this bound are occupied. Defer searching above it until
    // another allocation: a close may make the same slot available again.
    next_fd: usize,
    occupied: Bitmap<AX_FILE_LIMIT>,
    always_ready: Bitmap<AX_FILE_LIMIT>,
}

impl FileTable {
    pub fn get(&self, fd: usize) -> Option<&FileDescriptor> {
        self.slots.get(fd)?.as_ref()
    }

    pub fn set_cloexec(&mut self, fd: usize, enabled: bool) -> AxResult<()> {
        self.slots
            .get_mut(fd)
            .and_then(Option::as_mut)
            .ok_or(AxError::BadFileDescriptor)?
            .cloexec = enabled;
        Ok(())
    }

    pub fn ids(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        (&self.occupied).into_iter()
    }

    pub fn count(&self) -> usize {
        self.occupied.len()
    }

    pub fn always_ready(&self) -> &Bitmap<AX_FILE_LIMIT> {
        &self.always_ready
    }

    pub fn add(&mut self, entry: FileDescriptor) -> AxResult<usize> {
        self.add_in_range(entry, 0, AX_FILE_LIMIT)
    }

    pub fn add_in_range(
        &mut self,
        entry: FileDescriptor,
        min: usize,
        limit: usize,
    ) -> AxResult<usize> {
        self.add_with(min, limit, || entry)
    }

    // Search and install under the same writer. Never consume the caller's
    // descriptor on EMFILE so it can be dropped outside the table lock.
    pub(super) fn add_with(
        &mut self,
        min: usize,
        limit: usize,
        entry: impl FnOnce() -> FileDescriptor,
    ) -> AxResult<usize> {
        let start = min.max(self.next_fd);
        let limit = limit.min(AX_FILE_LIMIT);
        if start >= limit {
            return Err(AxError::TooManyOpenFiles);
        }
        let fd = if self.slots.get(start).is_some_and(Option::is_some) {
            // Bitmap::next_false_index takes the full bitmap by value.
            BitOps::next_false_index(self.occupied.as_value(), start)
                .filter(|&fd| fd < limit)
                .ok_or(AxError::TooManyOpenFiles)?
        } else {
            start
        };
        self.install(start, fd, entry());
        Ok(fd)
    }

    pub fn add_at(&mut self, fd: usize, entry: FileDescriptor) -> AxResult<usize> {
        if fd >= AX_FILE_LIMIT || self.slots.get(fd).is_some_and(Option::is_some) {
            return Err(AxError::BadFileDescriptor);
        }
        self.install(fd, fd, entry);
        Ok(fd)
    }

    // [start, fd) was occupied. Advance past it only if we searched from
    // the lower bound. F_DUPFD and dup3 can leave lower slots free.
    fn install(&mut self, start: usize, fd: usize, entry: FileDescriptor) {
        debug_assert!(fd < AX_FILE_LIMIT && self.get(fd).is_none());
        let ready = entry.inner.as_file().always_read_write_ready();
        if fd < self.slots.len() {
            self.slots[fd] = Some(entry);
        } else {
            if fd > self.slots.len() {
                self.slots.resize_with(fd, || None);
            }
            self.slots.push(Some(entry));
        }
        self.always_ready.set(fd, ready);
        self.occupied.set(fd, true);
        if start == self.next_fd {
            self.next_fd = fd + 1;
        }
    }

    pub fn remove(&mut self, fd: usize) -> Option<FileDescriptor> {
        let old = self.slots.get_mut(fd)?.take()?;
        self.next_fd = self.next_fd.min(fd);
        self.occupied.set(fd, false);
        self.always_ready.set(fd, false);
        if fd + 1 == self.slots.len() {
            while self.slots.last().is_some_and(Option::is_none) {
                self.slots.pop();
            }
        }
        Some(old)
    }
}
