use alloc::vec::Vec;

use axerrno::{AxError, AxResult};
use bitmaps::Bitmap;

use super::FileDescriptor;
use crate::task::AX_FILE_LIMIT;

#[derive(Clone, Default)]
pub struct FileTable {
    slots: Vec<Option<FileDescriptor>>,
    first_free: usize,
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
        let fd = self.available_fd(min, limit)?;
        self.add_at(fd, entry)
    }

    pub(super) fn available_fd(&self, min: usize, limit: usize) -> AxResult<usize> {
        let start = min.max(self.first_free);
        let fd = if start >= limit.min(AX_FILE_LIMIT) {
            return Err(AxError::TooManyOpenFiles);
        } else if !self.occupied.get(start) {
            start
        } else {
            self.occupied.next_false_index(start)
                .filter(|&fd| fd < limit).ok_or(AxError::TooManyOpenFiles)?
        };
        Ok(fd)
    }

    pub fn add_at(&mut self, fd: usize, entry: FileDescriptor) -> AxResult<usize> {
        if fd >= AX_FILE_LIMIT || self.occupied.get(fd) {
            return Err(AxError::BadFileDescriptor);
        }
        if fd >= self.slots.len() {
            self.slots.resize_with(fd + 1, || None);
        }
        self.always_ready
            .set(fd, entry.inner.as_file().always_read_write_ready());
        self.slots[fd] = Some(entry);
        self.occupied.set(fd, true);
        if fd == self.first_free {
            self.first_free = if fd + 1 >= self.slots.len() || !self.occupied.get(fd + 1) {
                fd + 1
            } else {
                self.occupied.next_false_index(fd).unwrap_or(AX_FILE_LIMIT)
            };
        }
        Ok(fd)
    }

    pub fn remove(&mut self, fd: usize) -> Option<FileDescriptor> {
        let old = self.slots.get_mut(fd)?.take()?;
        self.first_free = self.first_free.min(fd);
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
