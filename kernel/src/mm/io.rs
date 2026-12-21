use core::mem::{self, MaybeUninit};

use axerrno::{AxError, AxResult};
use axio::prelude::*;
use bytemuck::AnyBitPattern;
use starry_vm::{VmPtr, vm_read_slice, vm_write_slice};

#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern)]
pub struct IoVec {
    pub iov_base: *mut u8,
    pub iov_len: isize,
}

const INLINE_IOVS: usize = 4;

pub struct IoVectorBuf {
    iovs: *const IoVec,
    iovcnt: usize,
    len: usize,
    inline: [IoVec; INLINE_IOVS],
}

impl Default for IoVectorBuf {
    fn default() -> Self {
        Self {
            iovs: core::ptr::null(),
            iovcnt: 0,
            len: 0,
            inline: [IoVec {
                iov_base: core::ptr::null_mut(),
                iov_len: 0,
            }; INLINE_IOVS],
        }
    }
}

impl IoVectorBuf {
    pub fn new(iovs: *const IoVec, iovcnt: usize) -> AxResult<Self> {
        if iovcnt > 1024 {
            return Err(AxError::InvalidInput);
        }
        let mut len = 0;
        let mut inline = [IoVec {
            iov_base: core::ptr::null_mut(),
            iov_len: 0,
        }; INLINE_IOVS];
        if iovcnt <= INLINE_IOVS {
            let mut tmp = [MaybeUninit::<IoVec>::uninit(); INLINE_IOVS];
            if iovcnt > 0 {
                vm_read_slice(iovs, &mut tmp[..iovcnt])?;
                for i in 0..iovcnt {
                    // SAFETY: `vm_read_slice` initialized `tmp[..iovcnt]`, and `IoVec` is `AnyBitPattern`.
                    let iov = unsafe { tmp[i].assume_init() };
                    if iov.iov_len < 0 {
                        return Err(AxError::InvalidInput);
                    }
                    len += iov.iov_len as usize;
                    inline[i] = iov;
                }
            }
        } else {
            for i in 0..iovcnt {
                let iov = iovs.wrapping_add(i).vm_read()?;
                if iov.iov_len < 0 {
                    return Err(AxError::InvalidInput);
                }
                len += iov.iov_len as usize;
            }
        }
        Ok(Self {
            iovs,
            iovcnt,
            len,
            inline,
        })
    }

    #[inline]
    fn get(&self, idx: usize) -> AxResult<IoVec> {
        if self.iovcnt <= INLINE_IOVS {
            Ok(self.inline[idx])
        } else {
            Ok(self.iovs.wrapping_add(idx).vm_read()?)
        }
    }

    pub fn read_with(
        self,
        mut f: impl FnMut(*const u8, usize) -> AxResult<usize>,
    ) -> AxResult<usize> {
        let mut count = 0;
        for i in 0..self.iovcnt {
            let iov = self.get(i)?;
            if iov.iov_len == 0 {
                continue;
            }
            let read = f(iov.iov_base, iov.iov_len as usize)?;
            if read == 0 {
                break;
            }
            count += read;
        }
        Ok(count)
    }

    pub fn fill_with(
        self,
        mut f: impl FnMut(*mut u8, usize) -> AxResult<usize>,
    ) -> AxResult<usize> {
        let mut count = 0;
        for i in 0..self.iovcnt {
            let iov = self.get(i)?;
            if iov.iov_len == 0 {
                continue;
            }
            let written = f(iov.iov_base, iov.iov_len as usize)?;
            if written == 0 {
                break;
            }
            count += written;
        }
        Ok(count)
    }

    /// Already validated and copied into the kernel. Never walk user iovecs
    /// while a memory inode is locked.
    pub(crate) fn inline_vecs(&self) -> Option<&[IoVec]> {
        self.inline.get(..self.iovcnt)
    }

    pub fn into_io(self) -> IoVectorBufIo {
        IoVectorBufIo {
            inner: self,
            start: 0,
            offset: 0,
        }
    }
}

pub struct IoVectorBufIo {
    inner: IoVectorBuf,
    start: usize,
    offset: usize,
}

impl IoVectorBufIo {
    fn skip_empty(&mut self) -> AxResult<()> {
        while self.start < self.inner.iovcnt {
            let iov = self.inner.get(self.start)?;
            if iov.iov_len as usize > self.offset {
                break;
            }
            self.offset = 0;
            self.start += 1;
        }
        Ok(())
    }
}

impl Read for IoVectorBufIo {
    fn read(&mut self, buf: &mut [u8]) -> AxResult<usize> {
        let mut count = 0;
        loop {
            self.skip_empty()?;
            if self.start >= self.inner.iovcnt {
                break;
            }
            let iov = self.inner.get(self.start)?;
            let len = (iov.iov_len as usize - self.offset).min(buf.len() - count);
            if len == 0 {
                break;
            }
            vm_read_slice(iov.iov_base.wrapping_add(self.offset), unsafe {
                mem::transmute::<&mut [u8], &mut [MaybeUninit<u8>]>(&mut buf[count..count + len])
            })?;
            self.offset += len;
            self.inner.len -= len;
            count += len;
        }
        Ok(count)
    }
}

impl Write for IoVectorBufIo {
    fn write(&mut self, buf: &[u8]) -> AxResult<usize> {
        let mut count = 0;
        loop {
            self.skip_empty()?;
            if self.start >= self.inner.iovcnt {
                break;
            }
            let iov = self.inner.get(self.start)?;
            let len = (iov.iov_len as usize - self.offset).min(buf.len() - count);
            if len == 0 {
                break;
            }
            vm_write_slice(
                iov.iov_base.wrapping_add(self.offset),
                &buf[count..count + len],
            )?;
            self.offset += len;
            self.inner.len -= len;
            count += len;
        }
        Ok(count)
    }

    fn flush(&mut self) -> AxResult {
        Ok(())
    }
}

impl IoBuf for IoVectorBufIo {
    fn remaining(&self) -> usize {
        self.inner.len
    }
}

impl IoBufMut for IoVectorBufIo {
    fn write_page_batch(&mut self, pages: &[&[u8]]) -> Option<AxResult<usize>> {
        // Batch complete pages fitting the current iovec under one user-copy
        // guard. A split page uses the ordinary write path to cross iovecs.
        let mut done = 0;
        let mut rest = pages;
        while !rest.is_empty() {
            if self.skip_empty().is_err() || self.start >= self.inner.iovcnt {
                return (done != 0).then_some(Ok(done));
            }
            let Ok(iov) = self.inner.get(self.start) else {
                return (done != 0).then_some(Ok(done));
            };
            if iov.iov_len <= 0 {
                return (done != 0).then_some(Ok(done));
            }
            let left = (iov.iov_len as usize).saturating_sub(self.offset).min(self.inner.len);
            if left == 0 {
                break;
            }
            let mut bytes = 0;
            let mut count = 0;
            for page in rest {
                if page.len() > left - bytes {
                    break;
                }
                bytes += page.len();
                count += 1;
            }
            let mut dst = super::VmBytesMut::new(iov.iov_base.wrapping_add(self.offset), left);
            let result = if count == 0 {
                count = 1;
                bytes = rest[0].len();
                self.write(rest[0])
            } else if let Some(res) = dst.write_page_batch(&rest[..count]) {
                if let Ok(n) = res {
                    self.offset += n;
                    self.inner.len -= n;
                }
                res
            } else if done == 0 {
                return None;
            } else {
                break;
            };
            match result {
                Ok(n) => {
                    done += n;
                    if n < bytes {
                        break;
                    }
                }
                Err(e) if done == 0 => return Some(Err(e)),
                Err(_) => break,
            }
            rest = &rest[count..];
        }
        Some(Ok(done))
    }

    fn remaining_mut(&self) -> usize {
        self.inner.len
    }
}
