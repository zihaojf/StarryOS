use alloc::sync::Arc;

use axerrno::{AxError, AxResult};
use axfs::FileBackend;
use axhal::paging::{MappingFlags, PageSize};
use axtask::current;
use linux_raw_sys::general::*;
use memory_addr::{MemoryAddr, VirtAddr, align_up_4k};
use starry_vm::{vm_load, vm_write_slice};

use crate::{
    file::{File, FileLike},
    mm::{AddrSpace, Backend, SharedPages},
    pseudofs::{Device, DeviceMmap},
    task::AsThread,
};

bitflags::bitflags! {
    /// `PROT_*` flags for use with [`sys_mmap`].
    ///
    /// For `PROT_NONE`, use `ProtFlags::empty()`.
    #[derive(Debug, Clone, Copy)]
    struct MmapProt: u32 {
        /// Page can be read.
        const READ = PROT_READ;
        /// Page can be written.
        const WRITE = PROT_WRITE;
        /// Page can be executed.
        const EXEC = PROT_EXEC;
        /// Extend change to start of growsdown vma (mprotect only).
        const GROWDOWN = PROT_GROWSDOWN;
        /// Extend change to start of growsup vma (mprotect only).
        const GROWSUP = PROT_GROWSUP;
    }
}

impl From<MmapProt> for MappingFlags {
    fn from(value: MmapProt) -> Self {
        let mut flags = MappingFlags::USER;
        if value.contains(MmapProt::READ) {
            flags |= MappingFlags::READ;
        }
        if value.contains(MmapProt::WRITE) {
            flags |= MappingFlags::WRITE;
        }
        if value.contains(MmapProt::EXEC) {
            flags |= MappingFlags::EXECUTE;
        }
        flags
    }
}

bitflags::bitflags! {
    /// flags for sys_mmap
    ///
    /// See <https://github.com/bminor/glibc/blob/master/bits/mman.h>
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    struct MmapFlags: u32 {
        /// Share changes
        const SHARED = MAP_SHARED;
        /// Share changes, but fail if mapping flags contain unknown
        const SHARED_VALIDATE = MAP_SHARED_VALIDATE;
        /// Changes private; copy pages on write.
        const PRIVATE = MAP_PRIVATE;
        /// Map address must be exactly as requested, no matter whether it is available.
        const FIXED = MAP_FIXED;
        /// Same as `FIXED`, but if the requested address overlaps an existing
        /// mapping, the call fails instead of replacing the existing mapping.
        const FIXED_NOREPLACE = MAP_FIXED_NOREPLACE;
        /// Don't use a file.
        const ANONYMOUS = MAP_ANONYMOUS;
        /// Populate the mapping.
        const POPULATE = MAP_POPULATE;
        /// Don't check for reservations.
        const NORESERVE = MAP_NORESERVE;
        /// Allocation is for a stack.
        const STACK = MAP_STACK;
        /// Huge page
        const HUGE = MAP_HUGETLB;
        /// Huge page 1g size
        const HUGE_1GB = MAP_HUGETLB | MAP_HUGE_1GB;
        /// Deprecated flag
        const DENYWRITE = MAP_DENYWRITE;

        /// Mask for type of mapping
        const TYPE = MAP_TYPE;
    }
}

fn place_mapping(
    aspace: &mut AddrSpace, addr: usize, length: usize, page_size: PageSize, private_anon: bool,
) -> AxResult<VirtAddr> {
    let align = page_size as usize;
    let hint = VirtAddr::from(addr.align_down(page_size));
    let preferred = if addr == 0 && page_size == PageSize::Size4K
        && private_anon
        && (length >= PageSize::Size2M as usize
            || (cfg!(target_arch = "loongarch64") && length >= 16384))
    {
        let alignment = if length >= PageSize::Size2M as usize {
            PageSize::Size2M as usize
        } else {
            32 * 1024 // LA64 pair of 16 KiB translations
        };
        // Round the search span only. Neither padding nor a partial
        // final superpage becomes accessible to the caller.
        length.checked_add(alignment - 1)
            .and_then(|n| aspace.find_mmap_area(hint, n & !(alignment - 1), alignment))
    } else { None };
    preferred.or_else(|| aspace.find_mmap_area(hint, length, align)).ok_or(AxError::NoMemory)
}

/// Only unhinted private anonymous reservations and small, one-area
/// releases. Every refusal precedes the first change to the VMA tree.
pub(crate) fn try_anon_syscall(
    ctx: &axhal::uspace::UserContext,
    proc: &crate::task::ProcessData,
    irq: &kernel_guard::NoPreemptIrqSave,
) -> Option<AxResult<isize>> {
    use syscalls::Sysno;
    if !axtask::SINGLE_CPU {
        return None;
    }
    let nr = ctx.sysno();
    // SAFETY: The UP trap guard already excludes preemption and IRQs.
    // This path never sleeps, takes only a try_lock on the address space,
    // and drops all references before the caller can release its guard.
    let memory = unsafe { proc.memory.read_irq_off(irq) };
    if nr == Sysno::brk as usize {
        return super::adjust_brk::<true>(memory, ctx.arg0()).map(Ok);
    }
    let length = ctx.arg1().checked_add(4095)? & !4095;
    if length == 0 { return None; }
    let mut space = memory.aspace.try_lock()?;
    if nr == Sysno::mmap as usize {
        let flags = MmapFlags::from_bits(ctx.arg3() as u32)?;
        let required = MmapFlags::PRIVATE | MmapFlags::ANONYMOUS;
        if ctx.arg0() != 0 || ctx.arg4() as i32 > 0 || ctx.arg5() != 0
            || !flags.contains(required)
            || !(required | MmapFlags::NORESERVE | MmapFlags::STACK).contains(flags)
            || !space.short_mmap_scan()
        {
            return None;
        }
        let prot = MmapProt::from_bits(ctx.arg2() as u32)?;
        if let Some(res) = space.try_mmap_compact_anon(length, prot.into()) {
            return Some(res.map(|addr| addr.as_usize() as isize));
        }
        let start = match place_mapping(&mut space, 0, length, PageSize::Size4K, true) {
            Ok(addr) => addr,
            Err(err) => return Some(Err(err)),
        };
        let backend = Backend::new_alloc(start, PageSize::Size4K);
        return Some(space.map(start, length, prot.into(), false, backend)
            .map(|()| start.as_usize() as isize));
    }
    let start = VirtAddr::from(ctx.arg0());
    if nr == Sysno::mprotect as usize {
        let prot = MmapProt::from_bits(ctx.arg2() as u32)?;
        if prot.intersects(MmapProt::GROWDOWN | MmapProt::GROWSUP) {
            return Some(Err(AxError::InvalidInput));
        }
        if let Some(res) = space.try_protect_compact_anon(start, length, prot.into()) {
            return Some(res.map(|()| 0));
        }
        if let Some(res) = space.try_protect_simple_anon(start, length, prot.into()) {
            return Some(res.map(|()| 0));
        }
        if !space.simple_anon_edit(start, length, true) {
            return None;
        }
        return Some(space.protect(start, length, prot.into()).map(|()| 0));
    }
    let discard = nr == Sysno::madvise as usize && ctx.arg2() as i32 == MADV_DONTNEED as i32;
    if discard {
        if length <= 256 * 4096
            && let Some(res) = space.try_discard_compact_anon(start, length)
        {
            return Some(res.map(|()| 0));
        }
        if length > 64 * 4096 {
            return space.try_sparse_anon_discard(start, length).map(|r| r.map(|()| 0));
        }
    }
    if !discard && nr == Sysno::munmap as usize {
        if let Some(res) = space.try_unmap_compact_anon(start, length) {
            return Some(res.map(|()| 0));
        }
        if let Some(res) = space.try_unmap_simple_anon(start, length) {
            return Some(res.map(|()| 0));
        }
    }
    if (!discard && nr != Sysno::munmap as usize) || !space.simple_anon_edit(start, length, discard) {
        return None;
    }
    let result = if discard {
        space.discard_pages(start, length)
    } else {
        space.unmap(start, length)
    };
    Some(result.map(|()| 0))
}

pub fn sys_mmap(
    addr: usize,
    length: usize,
    prot: u32,
    flags: u32,
    fd: i32,
    offset: isize,
) -> AxResult<isize> {
    if length == 0 {
        return Err(AxError::InvalidInput);
    }

    let curr = current();
    let memory = curr.as_thread().proc_data.memory();
    let mut aspace = memory.aspace.lock();
    let permission_flags = MmapProt::from_bits_truncate(prot);
    // TODO: check illegal flags for mmap
    let map_flags = match MmapFlags::from_bits(flags) {
        Some(flags) => flags,
        None => {
            warn!("unknown mmap flags: {flags}");
            if (flags & MmapFlags::TYPE.bits()) == MmapFlags::SHARED_VALIDATE.bits() {
                return Err(AxError::OperationNotSupported);
            }
            MmapFlags::from_bits_truncate(flags)
        }
    };
    let map_type = map_flags & MmapFlags::TYPE;
    if !matches!(
        map_type,
        MmapFlags::PRIVATE | MmapFlags::SHARED | MmapFlags::SHARED_VALIDATE
    ) {
        return Err(AxError::InvalidInput);
    }
    if map_flags.contains(MmapFlags::ANONYMOUS) != (fd <= 0) {
        return Err(AxError::InvalidInput);
    }
    if fd <= 0 && offset != 0 {
        return Err(AxError::InvalidInput);
    }
    let offset: usize = offset.try_into().map_err(|_| AxError::InvalidInput)?;
    if !PageSize::Size4K.is_aligned(offset) {
        return Err(AxError::InvalidInput);
    }

    debug!(
        "sys_mmap <= addr: {addr:#x?}, length: {length:#x?}, prot: {permission_flags:?}, flags: \
         {map_flags:?}, fd: {fd:?}, offset: {offset:?}"
    );

    let page_size = if map_flags.contains(MmapFlags::HUGE_1GB) {
        PageSize::Size1G
    } else if map_flags.contains(MmapFlags::HUGE) {
        PageSize::Size2M
    } else {
        PageSize::Size4K
    };

    let start = addr.align_down(page_size);
    let end = (addr + length).align_up(page_size);
    let mut length = end - start;

    let start = if map_flags.intersects(MmapFlags::FIXED | MmapFlags::FIXED_NOREPLACE) {
        let dst_addr = VirtAddr::from(start);
        if !map_flags.contains(MmapFlags::FIXED_NOREPLACE) {
            aspace.unmap(dst_addr, length)?;
        }
        dst_addr
    } else {
        let private = map_type == MmapFlags::PRIVATE && map_flags.contains(MmapFlags::ANONYMOUS);
        place_mapping(&mut aspace, addr, length, page_size, private)?
    };

    let file = if fd > 0 {
        Some(File::from_fd(fd)?)
    } else {
        None
    };

    let backend = match map_type {
        MmapFlags::SHARED | MmapFlags::SHARED_VALIDATE => {
            if let Some(file) = file {
                let file = file.inner();
                // Keep the validated backend borrowed until a mapping
                // actually needs to retain a file handle.
                let backend = file.backend()?;
                match backend {
                    FileBackend::Cached(cache) => {
                        // TODO(mivik): file mmap page size
                        Backend::new_file(
                            start,
                            cache.clone(),
                            file.flags(),
                            offset,
                            &memory.aspace,
                        )
                    }
                    FileBackend::Direct(loc) => {
                        let device = loc
                            .entry()
                            .downcast::<Device>()
                            .map_err(|_| AxError::NoSuchDevice)?;

                        match device.mmap() {
                            DeviceMmap::None => {
                                return Err(AxError::NoSuchDevice);
                            }
                            DeviceMmap::ReadOnly => {
                                Backend::new_cow(start, page_size, backend.clone(), offset as u64, None)
                            }
                            DeviceMmap::Physical(mut range) => {
                                range.start += offset;
                                if range.is_empty() {
                                    return Err(AxError::InvalidInput);
                                }
                                length = length.min(range.size().align_down(page_size));
                                Backend::new_linear(
                                    start.as_usize() as isize - range.start.as_usize() as isize,
                                )
                            }
                            DeviceMmap::Cache(cache) => Backend::new_file(
                                start,
                                cache,
                                file.flags(),
                                offset,
                                &memory.aspace,
                            ),
                        }
                    }
                }
            } else {
                Backend::new_shared(start, Arc::new(SharedPages::new(length, PageSize::Size4K)?))
            }
        }
        MmapFlags::PRIVATE => {
            if let Some(file) = file {
                // Private mapping from a file
                let inner = file.inner();
                let backend = inner.backend()?.clone();
                let mut cow = Backend::new_cow(start, page_size, backend, offset as u64, None);
                if !permission_flags.contains(MmapProt::WRITE)
                    && page_size == PageSize::Size4K
                    && matches!(inner.backend(), Ok(FileBackend::Cached(_)))
                {
                    let ino = inner.location().entry().inode();
                    cow = cow.with_elf_pages(
                        crate::mm::shared_ro_file_pages(ino),
                    );
                }
                cow
            } else {
                Backend::new_alloc(start, page_size)
            }
        }
        _ => return Err(AxError::InvalidInput),
    };

    let ro_cached = matches!(map_type, MmapFlags::PRIVATE | MmapFlags::SHARED)
        && fd > 0
        && !permission_flags.contains(MmapProt::WRITE)
        && length <= 2 * 1024 * 1024;
    let populate = map_flags.contains(MmapFlags::POPULATE);
    let map_flags_eff: MappingFlags = permission_flags.into();
    aspace.map(start, length, map_flags_eff, populate, backend)?;
    if !populate && ro_cached {
        aspace.prefault_ro_file(start, length, map_flags_eff);
    }

    Ok(start.as_usize() as _)
}

pub fn sys_munmap(addr: usize, length: usize) -> AxResult<isize> {
    debug!("sys_munmap <= addr: {addr:#x}, length: {length:x}");
    let curr = current();
    let memory = curr.as_thread().proc_data.memory();
    let mut aspace = memory.aspace.lock();
    let length = align_up_4k(length);
    let start_addr = VirtAddr::from(addr);
    aspace.unmap(start_addr, length)?;
    Ok(0)
}

pub fn sys_mprotect(addr: usize, length: usize, prot: u32) -> AxResult<isize> {
    // TODO: implement PROT_GROWSUP & PROT_GROWSDOWN
    let Some(permission_flags) = MmapProt::from_bits(prot) else {
        return Err(AxError::InvalidInput);
    };
    debug!("sys_mprotect <= addr: {addr:#x}, length: {length:x}, prot: {permission_flags:?}");

    if permission_flags.contains(MmapProt::GROWDOWN | MmapProt::GROWSUP) {
        return Err(AxError::InvalidInput);
    }

    let curr = current();
    let memory = curr.as_thread().proc_data.memory();
    let mut aspace = memory.aspace.lock();
    let length = align_up_4k(length);
    let start_addr = VirtAddr::from(addr);
    aspace.protect(start_addr, length, permission_flags.into())?;

    Ok(0)
}

pub fn sys_mremap(addr: usize, old_size: usize, new_size: usize, flags: u32) -> AxResult<isize> {
    debug!(
        "sys_mremap <= addr: {addr:#x}, old_size: {old_size:x}, new_size: {new_size:x}, flags: \
         {flags:#x}"
    );

    // TODO: full implementation

    if !addr.is_multiple_of(PageSize::Size4K as usize) {
        return Err(AxError::InvalidInput);
    }
    let addr = VirtAddr::from(addr);

    let curr = current();
    let memory = curr.as_thread().proc_data.memory();
    let aspace = memory.aspace.lock();
    let old_size = align_up_4k(old_size);
    let new_size = align_up_4k(new_size);

    let flags = aspace
        .find_area(addr)
        .map(|a| a.flags())
        .or_else(|| aspace.compact_flags(addr))
        .ok_or(AxError::NoMemory)?;
    drop(aspace);
    let new_addr = sys_mmap(
        addr.as_usize(),
        new_size,
        flags.bits() as _,
        MmapFlags::PRIVATE.bits(),
        -1,
        0,
    )? as usize;

    let copy_len = new_size.min(old_size);
    let data = vm_load(addr.as_ptr(), copy_len)?;
    vm_write_slice(new_addr as *mut u8, &data)?;

    sys_munmap(addr.as_usize(), old_size)?;

    Ok(new_addr as isize)
}

pub fn sys_madvise(addr: usize, length: usize, advice: i32) -> AxResult<isize> {
    debug!("sys_madvise <= addr: {addr:#x}, length: {length:x}, advice: {advice:#x}");
    if advice == MADV_DONTNEED as i32 {
        if !addr.is_multiple_of(4096) { return Err(AxError::InvalidInput); }
        if length == 0 { return Ok(0); }
        let rounded = length.checked_add(4095).ok_or(AxError::InvalidInput)? & !4095;
        addr.checked_add(rounded).ok_or(AxError::InvalidInput)?;
        current().as_thread().proc_data.memory().aspace.lock().discard_pages(addr.into(), rounded)?;
    }
    Ok(0)
}

pub fn sys_msync(addr: usize, length: usize, flags: u32) -> AxResult<isize> {
    debug!("sys_msync <= addr: {addr:#x}, length: {length:x}, flags: {flags:#x}");

    Ok(0)
}

pub fn sys_mlock(addr: usize, length: usize) -> AxResult<isize> {
    sys_mlock2(addr, length, 0)
}

pub fn sys_mlock2(_addr: usize, _length: usize, _flags: u32) -> AxResult<isize> {
    Ok(0)
}
