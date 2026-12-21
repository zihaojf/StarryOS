use alloc::sync::Arc;
use core::ops::Deref;

use axpoll::Pollable;

use super::NodeOps;
use crate::{VfsError, VfsResult};

pub trait FileNodeOps: NodeOps + Pollable {
    /// Snapshot without sleeping, allocating, or doing I/O. A cache miss
    /// or a contended metadata lock must return None.
    fn try_metadata(&self) -> Option<crate::Metadata> { None }

    /// Publish a direct-memory append without sleeping. A miss must leave
    /// the visible length unchanged so the ordinary path can retry.
    fn try_set_memory_len(&self, _len: u64) -> bool { false }

    /// Storage shared by all names for an in-memory inode.
    fn memory_storage(&self) -> Option<&spin::Mutex<super::TypeMap>> {
        None
    }

    /// Reads a number of bytes starting from a given offset.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;

    /// Fills a page for buffered I/O. Filesystems may reuse clean file data here.
    fn read_page(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.read_at(buf, offset)
    }

    /// Writes a number of bytes starting from a given offset.
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;

    /// Writes a sequence of page-sized slices starting from `offset`,
    /// stopping at `total_bytes` across all slices.
    fn write_pages_at(&self, pages: &[&[u8]], total_bytes: usize, offset: u64) -> VfsResult<usize> {
        let mut written = 0usize;
        for &page in pages {
            let left = total_bytes.saturating_sub(written);
            if left == 0 {
                break;
            }
            let chunk = &page[..page.len().min(left)];
            let n = self.write_at(chunk, offset + written as u64)?;
            written += n;
            if n != chunk.len() {
                break;
            }
        }
        Ok(written)
    }

    /// Appends data to the file.
    ///
    /// Returns `(written, offset)` where `written` is the number of bytes
    /// written and `offset` is the new file size.
    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)>;

    /// Extend to at least this size before a buffered write.
    fn ensure_len(&self, end: u64) -> VfsResult<()> {
        if end > self.len()? {
            self.set_len(end)?;
        }
        Ok(())
    }

    /// Sets the size of the file.
    fn set_len(&self, len: u64) -> VfsResult<()>;

    /// Sets the file's symlink target.
    fn set_symlink(&self, target: &str) -> VfsResult<()>;

    /// Manipulates the underlying device parameters of special files.
    fn ioctl(&self, _cmd: u32, _arg: usize) -> VfsResult<usize> {
        Err(VfsError::NotATty)
    }
}

#[repr(transparent)]
pub struct FileNode(Arc<dyn FileNodeOps>);

impl Deref for FileNode {
    type Target = dyn FileNodeOps;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl From<FileNode> for Arc<dyn NodeOps> {
    fn from(node: FileNode) -> Self {
        node.0.clone()
    }
}

impl FileNode {
    pub fn new(ops: Arc<dyn FileNodeOps>) -> Self {
        Self(ops)
    }

    pub fn inner(&self) -> &Arc<dyn FileNodeOps> {
        &self.0
    }

    pub fn downcast<T: FileNodeOps>(self: &Arc<Self>) -> VfsResult<Arc<T>> {
        self.0
            .clone()
            .into_any()
            .downcast()
            .map_err(|_| VfsError::InvalidInput)
    }
}
