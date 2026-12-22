mod ext;
mod impls;

pub use self::ext::{IoBufExt, IoBufMutExt};

/// A trait for byte buffers that can be used as a source of bytes to read.
///
/// This is an optional extension to [`Read`](crate::Read). A reader may not have a deterministic
/// length, but an `IoBuf` can report how many bytes are remaining to be read.
pub trait IoBuf {
    /// Low three address bits of the next contiguous buffer, when known.
    fn read_offset_mod8(&self) -> Option<usize> { None }

    /// Returns the number of bytes between the current position and the end of the buffer.
    /// Returns `(va, len)` if this buffer is a contiguous user-space source.
    fn user_slice(&self) -> Option<(usize, usize)> { None }

    /// Advances the buffer after an out-of-band read from its user-space slice.
    fn advance_user(&mut self, _n: usize) {}

    /// Returns the number of bytes remaining in the buffer.
    fn remaining(&self) -> usize;

    /// Returns `true` if there are no remaining bytes in the buffer.
    #[inline]
    fn is_empty(&self) -> bool {
        self.remaining() == 0
    }
}

/// A trait for byte buffers that can be used as a destination for bytes to write.
///
/// This is an optional extension to [`Write`](crate::Write). A writer may not have a deterministic
/// length, but an `IoBufMut` can report how much space is remaining to be written.
pub trait IoBufMut {
    /// Optional scatter-source write under one destination access guard.
    fn write_page_batch(&mut self, _pages: &[&[u8]]) -> Option<crate::Result<usize>> { None }

    /// Writes a batch of immutable pages, optionally retaining COW references.
    ///
    /// # Safety
    /// Every slice must lie within one kernel direct-mapped 4 KiB COW frame
    /// held immutable by a staged TX reference through the end of this call.
    unsafe fn write_staged_pages(&mut self, pages: &[&[u8]]) -> Option<crate::Result<usize>> {
        self.write_page_batch(pages)
    }

    /// Low three address bits of the next contiguous buffer, when known.
    fn write_offset_mod8(&self) -> Option<usize> { None }

    /// Returns `(va, len)` if this buffer is a direct user-space destination.
    fn direct_rx_target(&self) -> Option<(usize, usize)> { None }

    /// Advances the buffer after an out-of-band direct write into its target.
    fn advance_direct_rx(&mut self, _n: usize) {}

    /// Returns the number of bytes that can be written from the current position until the end of
    /// the buffer is reached.
    fn remaining_mut(&self) -> usize;

    /// Returns `true` if there is no remaining space in the buffer.
    #[inline]
    fn is_full(&self) -> bool {
        self.remaining_mut() == 0
    }
}
