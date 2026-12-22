#[cfg(feature = "alloc")]
use alloc::{boxed::Box, collections::VecDeque, vec::Vec};
use core::io::BorrowedCursor;

use crate::{IoBuf, IoBufMut};

// =============================================================================
// Forwarding implementations

impl<R: IoBuf + ?Sized> IoBuf for &R {
    #[inline]
    fn remaining(&self) -> usize {
        (**self).remaining()
    }
    fn read_offset_mod8(&self) -> Option<usize> { (**self).read_offset_mod8() }
}

impl<W: IoBufMut + ?Sized> IoBufMut for &W {
    #[inline]
    fn remaining_mut(&self) -> usize {
        (**self).remaining_mut()
    }
    fn write_offset_mod8(&self) -> Option<usize> { (**self).write_offset_mod8() }
}

impl<R: IoBuf + ?Sized> IoBuf for &mut R {
    #[inline]
    fn remaining(&self) -> usize {
        (**self).remaining()
    }
    fn read_offset_mod8(&self) -> Option<usize> { (**self).read_offset_mod8() }
    fn user_slice(&self) -> Option<(usize, usize)> { (**self).user_slice() }
    fn advance_user(&mut self, n: usize) { (**self).advance_user(n); }
}

impl<W: IoBufMut + ?Sized> IoBufMut for &mut W {
    fn write_page_batch(&mut self, pages: &[&[u8]]) -> Option<crate::Result<usize>> {
        (**self).write_page_batch(pages)
    }

    unsafe fn write_staged_pages(&mut self, pages: &[&[u8]]) -> Option<crate::Result<usize>> {
        // SAFETY: the caller holds the staged references for this call.
        unsafe { (**self).write_staged_pages(pages) }
    }

    fn direct_rx_target(&self) -> Option<(usize, usize)> { (**self).direct_rx_target() }
    fn advance_direct_rx(&mut self, n: usize) { (**self).advance_direct_rx(n); }

    #[inline]
    fn remaining_mut(&self) -> usize {
        (**self).remaining_mut()
    }
    fn write_offset_mod8(&self) -> Option<usize> { (**self).write_offset_mod8() }
}

#[cfg(feature = "alloc")]
impl<R: IoBuf + ?Sized> IoBuf for Box<R> {
    #[inline]
    fn remaining(&self) -> usize {
        (**self).remaining()
    }
    fn read_offset_mod8(&self) -> Option<usize> { (**self).read_offset_mod8() }
}

#[cfg(feature = "alloc")]
impl<W: IoBufMut + ?Sized> IoBufMut for Box<W> {
    #[inline]
    fn remaining_mut(&self) -> usize {
        (**self).remaining_mut()
    }
    fn write_offset_mod8(&self) -> Option<usize> { (**self).write_offset_mod8() }
}

// =============================================================================
// In-memory buffer implementations

impl IoBuf for [u8] {
    #[inline]
    fn remaining(&self) -> usize {
        self.len()
    }
}

impl IoBufMut for [u8] {
    #[inline]
    fn remaining_mut(&self) -> usize {
        self.len()
    }
}

#[cfg(feature = "alloc")]
impl IoBufMut for Vec<u8> {
    #[inline]
    fn remaining_mut(&self) -> usize {
        // A vector can never have more than isize::MAX bytes
        isize::MAX as usize - self.len()
    }
}

#[cfg(feature = "alloc")]
impl IoBufMut for VecDeque<u8> {
    #[inline]
    fn remaining_mut(&self) -> usize {
        // A vector can never have more than isize::MAX bytes
        isize::MAX as usize - self.len()
    }
}

impl IoBufMut for BorrowedCursor<'_> {
    #[inline]
    fn remaining_mut(&self) -> usize {
        self.capacity()
    }
}
