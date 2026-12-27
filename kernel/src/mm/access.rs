use alloc::string::String;
use core::{
    alloc::Layout,
    ffi::c_char,
    hint::unlikely,
    mem::{MaybeUninit, transmute},
    ptr, slice, str,
};

use axerrno::{AxError, AxResult};
use axhal::{
    asm::user_copy,
    paging::MappingFlags,
    trap::{PAGE_FAULT, register_trap_handler},
};
use axio::prelude::*;
use axtask::current;
use extern_trait::extern_trait;
use kernel_guard::IrqSave;
use memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr};
use starry_vm::{VmError, VmIo, VmResult, vm_load_until_nul, vm_read_slice, vm_write_slice};

use crate::{
    config::{USER_SPACE_BASE, USER_SPACE_SIZE},
    task::AsThread,
};

/// Enables scoped access into user memory, allowing page faults to occur inside
/// kernel.
pub fn access_user_memory<R>(f: impl FnOnce() -> R) -> R {
    let curr = current();
    let Some(thr) = curr.try_as_thread() else {
        panic!("access_user_memory called outside of thread context");
    };

    thr.set_accessing_user_memory(true);
    let result = f();
    thr.set_accessing_user_memory(false);
    result
}

fn check_region(start: VirtAddr, layout: Layout, access_flags: MappingFlags) -> AxResult<()> {
    let align = layout.align();
    if start.as_usize() & (align - 1) != 0 {
        return Err(AxError::BadAddress);
    }

    let curr = current();
    let memory = curr.as_thread().proc_data.memory();
    let mut aspace = memory.aspace.lock();

    aspace.prepare_checked_range(start, layout.size())?;
    if !aspace.can_access_range(start, layout.size(), access_flags) {
        return Err(AxError::BadAddress);
    }

    let page_start = start.align_down_4k();
    let page_end = (start + layout.size()).align_up_4k();
    aspace.populate_area(page_start, page_end - page_start, access_flags)?;

    Ok(())
}

fn check_null_terminated<T: PartialEq + Default + 'static>(
    start: VirtAddr,
    access_flags: MappingFlags,
) -> AxResult<usize> {
    let align = Layout::new::<T>().align();
    if start.as_usize() & (align - 1) != 0 {
        return Err(AxError::BadAddress);
    }

    let curr = current();
    let memory = curr.as_thread().proc_data.memory();
    let mut page = start.align_down_4k();
    let mut addr = start.as_usize();
    let zero = T::default();

    access_user_memory(|| loop {
        // Release the lock before any faultable load. The fault handler
        // may need the same address space to populate the page.
        if !memory.aspace.lock().can_access_range(page, PAGE_SIZE_4K, access_flags) {
            return Err(AxError::BadAddress);
        }
        page += PAGE_SIZE_4K;
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        if core::any::TypeId::of::<T>() == core::any::TypeId::of::<c_char>() {
            // The first word may include bytes before the string, but lies
            // wholly within this checked page. Mask out those leading bytes.
            let mut skip = addr & 7;
            addr &= !7;
            while addr < page.as_usize() {
                let word = unsafe { load_user_word(addr)? } | ((1u64 << (skip * 8)) - 1);
                let nul = word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080;
                if nul != 0 {
                    return Ok(addr + nul.trailing_zeros() as usize / 8 - start.as_usize());
                }
                addr += 8;
                skip = 0;
            }
            continue;
        }
        while addr < page.as_usize() {
            // Preserve the element-specific terminator for non-byte arrays.
            if unsafe { (addr as *const T).read_volatile() } == zero {
                return Ok((addr - start.as_usize()) / size_of::<T>());
            }
            addr += size_of::<T>();
        }
    })
}

/// A pointer to user space memory.
#[repr(transparent)]
#[derive(PartialEq, Clone, Copy)]
pub struct UserPtr<T>(*mut T);

impl<T> From<usize> for UserPtr<T> {
    fn from(value: usize) -> Self {
        UserPtr(value as *mut _)
    }
}

impl<T> From<*mut T> for UserPtr<T> {
    fn from(value: *mut T) -> Self {
        UserPtr(value)
    }
}

impl<T> Default for UserPtr<T> {
    fn default() -> Self {
        Self(ptr::null_mut())
    }
}

impl<T> UserPtr<T> {
    const ACCESS_FLAGS: MappingFlags = MappingFlags::READ.union(MappingFlags::WRITE);

    pub fn address(&self) -> VirtAddr {
        VirtAddr::from_ptr_of(self.0)
    }

    pub fn cast<U>(self) -> UserPtr<U> {
        UserPtr(self.0 as *mut U)
    }

    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }

    pub fn get_as_mut(self) -> AxResult<&'static mut T> {
        check_region(self.address(), Layout::new::<T>(), Self::ACCESS_FLAGS)?;
        Ok(unsafe { &mut *self.0 })
    }

    pub fn get_as_mut_slice(self, len: usize) -> AxResult<&'static mut [T]> {
        check_region(
            self.address(),
            Layout::array::<T>(len).unwrap(),
            Self::ACCESS_FLAGS,
        )?;
        Ok(unsafe { slice::from_raw_parts_mut(self.0, len) })
    }

    pub fn get_as_mut_null_terminated(self) -> AxResult<&'static mut [T]>
    where
        T: PartialEq + Default + 'static,
    {
        let len = check_null_terminated::<T>(self.address(), Self::ACCESS_FLAGS)?;
        Ok(unsafe { slice::from_raw_parts_mut(self.0, len) })
    }
}

/// An immutable pointer to user space memory.
#[repr(transparent)]
#[derive(PartialEq, Clone, Copy)]
pub struct UserConstPtr<T>(*const T);

impl<T> From<usize> for UserConstPtr<T> {
    fn from(value: usize) -> Self {
        UserConstPtr(value as *const _)
    }
}

impl<T> From<*const T> for UserConstPtr<T> {
    fn from(value: *const T) -> Self {
        UserConstPtr(value)
    }
}

impl<T> Default for UserConstPtr<T> {
    fn default() -> Self {
        Self(ptr::null())
    }
}

impl<T> UserConstPtr<T> {
    const ACCESS_FLAGS: MappingFlags = MappingFlags::READ;

    pub fn address(&self) -> VirtAddr {
        VirtAddr::from_ptr_of(self.0)
    }

    pub fn cast<U>(self) -> UserConstPtr<U> {
        UserConstPtr(self.0 as *const U)
    }

    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }

    pub fn get_as_ref(self) -> AxResult<&'static T> {
        check_region(self.address(), Layout::new::<T>(), Self::ACCESS_FLAGS)?;
        Ok(unsafe { &*self.0 })
    }

    pub fn get_as_slice(self, len: usize) -> AxResult<&'static [T]> {
        check_region(
            self.address(),
            Layout::array::<T>(len).unwrap(),
            Self::ACCESS_FLAGS,
        )?;
        Ok(unsafe { slice::from_raw_parts(self.0, len) })
    }

    pub fn get_as_null_terminated(self) -> AxResult<&'static [T]>
    where
        T: PartialEq + Default + 'static,
    {
        let len = check_null_terminated::<T>(self.address(), Self::ACCESS_FLAGS)?;
        Ok(unsafe { slice::from_raw_parts(self.0, len) })
    }
}

impl UserConstPtr<c_char> {
    /// Get the pointer as `&str`, validating the memory region.
    pub fn get_as_str(self) -> AxResult<&'static str> {
        let slice = self.get_as_null_terminated()?;
        // SAFETY: c_char is u8
        let slice = unsafe { transmute::<&[c_char], &[u8]>(slice) };

        str::from_utf8(slice).map_err(|_| AxError::IllegalBytes)
    }
}

macro_rules! nullable {
    ($ptr:ident.$func:ident($($arg:expr),*)) => {
        if $ptr.is_null() {
            Ok(None)
        } else {
            Some($ptr.$func($($arg),*)).transpose()
        }
    };
}

pub(crate) use nullable;

#[register_trap_handler(PAGE_FAULT)]
fn handle_page_fault(vaddr: VirtAddr, access_flags: MappingFlags) -> bool {
    let _pf_prof = crate::profile::PageFaultGuard::enter();
    debug!("Page fault at {vaddr:#x}, access_flags: {access_flags:#x?}");

    let curr = current();
    let Some(thr) = curr.try_as_thread() else {
        return false;
    };

    if unlikely(!thr.is_accessing_user_memory()) {
        return false;
    }

    thr.proc_data
        .memory()
        .aspace
        .lock()
        .handle_page_fault(vaddr, access_flags)
}

pub fn vm_load_string(ptr: *const c_char) -> AxResult<String> {
    #[allow(clippy::unnecessary_cast)]
    let bytes = vm_load_until_nul(ptr as *const u8)?;
    String::from_utf8(bytes).map_err(|_| AxError::IllegalBytes)
}

// A descriptor borrow may not span a blocking page fault. user_copy's
// exception fixups let the caller retry after dropping the fd table guard.
#[unsafe(link_section = ".text.switch.read.read_resident")]
pub(crate) fn try_read_resident(src: *const u8, dst: &mut [u8]) -> bool {
    check_access(src.addr(), dst.len()).is_ok()
        && unsafe { copy_without_faults::<true>(dst.as_mut_ptr(), src, dst.len()) }
}

#[unsafe(link_section = ".text.switch.read.write_resident")]
pub(crate) fn try_write_resident(dst: *mut u8, src: &[u8]) -> bool {
    check_access(dst.addr(), src.len()).is_ok()
        && unsafe { copy_without_faults::<false>(dst, src.as_ptr(), src.len()) }
}

/// A bounded user range on the nonfaulting top-level syscall path. Verify
/// both bounds before taking file locks. No user reference is created.
pub(crate) struct ResidentBuffer<'a> {
    ptr: *mut u8,
    len: usize,
    _guard: &'a kernel_guard::NoPreemptIrqSave,
}

impl<'a> ResidentBuffer<'a> {
    #[inline(always)]
    pub fn new(ptr: *mut u8, len: usize, guard: &'a kernel_guard::NoPreemptIrqSave) -> Option<Self> {
        debug_assert!(!current().as_thread().is_accessing_user_memory());
        if len > PAGE_SIZE_4K - (ptr.addr() & (PAGE_SIZE_4K - 1)) { return None; }
        Self::bounded(ptr, len, guard)
    }

    /// Unlike a file cache writer, a socket writes only into unpublished
    /// queue space. It can safely abandon a partial copy on a second-page
    /// fault. The receive path commits only after the copyout succeeds.
    #[inline(always)]
    pub fn bounded(ptr: *mut u8, len: usize, guard: &'a kernel_guard::NoPreemptIrqSave) -> Option<Self> {
        debug_assert!(!current().as_thread().is_accessing_user_memory());
        if len > PAGE_SIZE_4K { return None; }
        check_access(ptr.addr(), len).ok()?;
        Some(Self { ptr, len, _guard: guard })
    }

    #[inline(always)]
    pub fn load(&self, dst: &mut [u8]) -> bool {
        // SAFETY: both ranges cover dst.len(). The exception fixup runs
        // with the IRQ guard still held and does not resolve the fault.
        dst.len() == self.len && unsafe { user_copy(dst.as_mut_ptr(), self.ptr, self.len) == 0 }
    }

    #[inline(always)]
    pub fn store(&self, src: &[u8]) -> bool {
        // SAFETY: a read can be shorter at EOF, never longer than requested.
        src.len() <= self.len && unsafe { user_copy(self.ptr, src.as_ptr(), src.len()) == 0 }
    }
}

/// Load from user memory on the top-level IRQ-off syscall fast path without
/// resolving page faults or repeating the nested user-access check.
#[inline(always)]
pub(crate) fn read_resident_top_level(
    src: *const u8, dst: &mut [u8], _guard: &kernel_guard::NoPreemptIrqSave,
) -> bool {
    debug_assert!(!current().as_thread().is_accessing_user_memory());
    check_access(src.addr(), dst.len()).is_ok()
        && unsafe { copy_irq_off::<true>(dst.as_mut_ptr(), src, dst.len()) }
}

/// Keep a short mailbox value in a register across the single-instruction
/// user access. A generic user_copy call would need an addressable array.
/// Unaligned words and every other length retain the ordinary copy path.
#[inline(always)]
pub(crate) fn read_resident_token(
    src: *const u8, len: usize, guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<[u8; 8]> {
    #[inline(never)]
    fn other(src: *const u8, len: usize, guard: &kernel_guard::NoPreemptIrqSave) -> Option<[u8; 8]> {
        let mut bytes = [0; 8];
        read_resident_top_level(src, &mut bytes[..len], guard).then_some(bytes)
    }
    let mut bytes = [0; 8];
    let ok = match len {
        1 => read_resident_top_level(src, &mut bytes[..1], guard),
        4 if src.addr() & 3 == 0 => read_resident_top_level(src, &mut bytes[..4], guard),
        _ => return other(src, len, guard),
    };
    ok.then_some(bytes)
}

/// Store only the delivered prefix. The mailbox owner still handles an
/// exception-table miss with the original bytes after dropping the guard.
#[inline(always)]
pub(crate) fn write_resident_token(
    dst: *mut u8, bytes: [u8; 8], len: usize, guard: &kernel_guard::NoPreemptIrqSave,
) -> bool {
    #[inline(never)]
    fn other(dst: *mut u8, bytes: [u8; 8], len: usize, guard: &kernel_guard::NoPreemptIrqSave) -> bool {
        write_resident_top_level(dst, &bytes[..len], guard)
    }
    match len {
        1 => write_resident_top_level(dst, &bytes[..1], guard),
        4 if dst.addr() & 3 == 0 => write_resident_top_level(dst, &bytes[..4], guard),
        _ => other(dst, bytes, len, guard),
    }
}

/// Initialize an output buffer at a top-level IRQ-off trap boundary.
/// A partial copy reports failure and leaves the buffer uninitialized.
#[inline(always)]
pub(crate) fn read_resident_uninit(
    src: *const u8, dst: &mut [MaybeUninit<u8>], _guard: &kernel_guard::NoPreemptIrqSave,
) -> bool {
    debug_assert!(!current().as_thread().is_accessing_user_memory());
    check_access(src.addr(), dst.len()).is_ok()
        && unsafe { copy_irq_off::<true>(dst.as_mut_ptr().cast(), src, dst.len()) }
}

/// Store to user memory on the top-level IRQ-off syscall fast path without
/// resolving page faults or repeating the nested user-access check.
#[inline(always)]
pub(crate) fn write_resident_top_level(
    dst: *mut u8, src: &[u8], _guard: &kernel_guard::NoPreemptIrqSave,
) -> bool {
    debug_assert!(!current().as_thread().is_accessing_user_memory());
    check_access(dst.addr(), src.len()).is_ok()
        && unsafe { copy_irq_off::<false>(dst, src.as_ptr(), src.len()) }
}

/// Short arrays of user words at a top-level IRQ-off syscall boundary.
/// Check the whole range first. Each word has a separate exception fixup
/// so aligned arrays may straddle a page without faulting under a lock.
#[inline(always)]
pub(crate) fn read_resident_iov2(
    addr: usize, guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<[usize; 4]> {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if addr & 7 == 0 && (addr & (memory_addr::PAGE_SIZE_4K - 1)) <= memory_addr::PAGE_SIZE_4K - 32 {
        debug_assert!(!current().as_thread().is_accessing_user_memory());
        if check_access(addr, 32).is_err() {
            return None;
        }
        let (w0, w1, w2, w3, ok): (usize, usize, usize, usize, usize);
        // SAFETY: 8-byte aligned and fully contained in one 4K page inside
        // the checked user range. IRQs and nested user copies are excluded.
        #[cfg(target_arch = "riscv64")]
        unsafe {
            core::arch::asm!(
                "2: ld {w0}, 0({a})",
                "3: ld {w1}, 8({a})",
                "4: ld {w2}, 16({a})",
                "5: ld {w3}, 24({a})",
                "li {ok}, 1",
                "j 7f",
                "6: li {ok}, 0",
                "7:",
                ".pushsection __ex_table, \"a\"",
                ".balign 8",
                ".quad 2b, 6b",
                ".quad 3b, 6b",
                ".quad 4b, 6b",
                ".quad 5b, 6b",
                ".popsection",
                a = in(reg) addr,
                w0 = out(reg) w0,
                w1 = out(reg) w1,
                w2 = out(reg) w2,
                w3 = out(reg) w3,
                ok = lateout(reg) ok,
                options(nostack),
            );
        }
        #[cfg(target_arch = "loongarch64")]
        unsafe {
            core::arch::asm!(
                "2: ld.d {w0}, {a}, 0",
                "3: ld.d {w1}, {a}, 8",
                "4: ld.d {w2}, {a}, 16",
                "5: ld.d {w3}, {a}, 24",
                "addi.d {ok}, $zero, 1",
                "b 7f",
                "6: addi.d {ok}, $zero, 0",
                "7:",
                ".pushsection __ex_table, \"a\"",
                ".balign 8",
                ".quad 2b, 6b",
                ".quad 3b, 6b",
                ".quad 4b, 6b",
                ".quad 5b, 6b",
                ".popsection",
                a = in(reg) addr,
                w0 = out(reg) w0,
                w1 = out(reg) w1,
                w2 = out(reg) w2,
                w3 = out(reg) w3,
                ok = lateout(reg) ok,
                options(nostack),
            );
        }
        return if unlikely(ok == 0) {
            None
        } else {
            Some([w0, w1, w2, w3])
        };
    }
    let mut raw = [0usize; 4];
    let bytes = bytemuck::cast_slice_mut::<usize, u8>(&mut raw);
    read_resident_words(addr as _, bytes, guard).then_some(raw)
}

#[inline(always)]
pub(crate) fn read_resident_words(
    src: *const u8, dst: &mut [u8], guard: &kernel_guard::NoPreemptIrqSave,
) -> bool {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if src.addr() & 7 == 0 && dst.len() <= 32 && dst.len().is_multiple_of(8) {
        debug_assert!(!current().as_thread().is_accessing_user_memory());
        if check_access(src.addr(), dst.len()).is_err() { return false; }
        // Common register-sized pairs (timespec, signal mask pointer
        // and size, descriptor bitset). Both instructions have individual
        // fault fixups. Commit the pair only after both loads succeeded.
        if dst.len() == 16 {
            let (lo, hi, ok): (u64, u64, usize);
            macro_rules! load_pair {
                ($first:literal, $second:literal, $success:literal, $jump:literal, $fault:literal) => {
                    // SAFETY: both words fit the checked user range. The
                    // IRQ guard remains live even across the second load.
                    unsafe {
                        core::arch::asm!(
                            $first, $second, $success, $jump, $fault, "5:",
                            ".pushsection __ex_table, \"a\"", ".balign 8",
                            ".quad 2b, 4b", ".quad 3b, 4b", ".popsection",
                            a = in(reg) src.addr(), lo = out(reg) lo, hi = out(reg) hi,
                            ok = lateout(reg) ok, options(nostack),
                        );
                    }
                }
            }
            #[cfg(target_arch = "riscv64")]
            load_pair!("2: ld {lo}, 0({a})", "3: ld {hi}, 8({a})",
                       "li {ok}, 1", "j 5f", "4: li {ok}, 0");
            #[cfg(target_arch = "loongarch64")]
            load_pair!("2: ld.d {lo}, {a}, 0", "3: ld.d {hi}, {a}, 8",
                       "addi.d {ok}, $zero, 1", "b 5f", "4: addi.d {ok}, $zero, 0");
            if unlikely(ok == 0) { return false; }
            dst[..8].copy_from_slice(&lo.to_ne_bytes());
            dst[8..].copy_from_slice(&hi.to_ne_bytes());
            return true;
        }
        for (i, chunk) in dst.chunks_exact_mut(8).enumerate() {
            // SAFETY: aligned word in the checked range. IRQs and nested
            // fault-enabled copies are excluded by the caller.
            let Ok(word) = (unsafe { load_user_word(src.addr() + i * 8) }) else { return false };
            chunk.copy_from_slice(&word.to_ne_bytes());
        }
        return true;
    }
    read_resident_top_level(src, dst, guard)
}

/// As for read_resident_words, leaving bulk and unaligned copies to user_copy.
#[inline(always)]
pub(crate) fn write_resident_words(
    dst: *mut u8, src: &[u8], guard: &kernel_guard::NoPreemptIrqSave,
) -> bool {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if dst.addr() & 7 == 0 && src.len() <= 32 && src.len().is_multiple_of(8) {
        debug_assert!(!current().as_thread().is_accessing_user_memory());
        if check_access(dst.addr(), src.len()).is_err() { return false; }
        if src.len() == 16 && (dst.addr() & 4095) <= 4096 - 16 {
            let lo = u64::from_ne_bytes(src[..8].try_into().unwrap());
            let hi = u64::from_ne_bytes(src[8..].try_into().unwrap());
            let ok: usize;
            macro_rules! store_pair {
                ($first:literal, $second:literal, $success:literal, $jump:literal, $fault:literal) => {
                    // SAFETY: both aligned stores are within one checked
                    // user page. Each fault reports the same miss as before.
                    unsafe {
                        core::arch::asm!(
                            $first, $second, $success, $jump, $fault, "5:",
                            ".pushsection __ex_table, \"a\"", ".balign 8",
                            ".quad 2b, 4b", ".quad 3b, 4b", ".popsection",
                            a = in(reg) dst.addr(), lo = in(reg) lo, hi = in(reg) hi,
                            ok = lateout(reg) ok, options(nostack),
                        );
                    }
                }
            }
            #[cfg(target_arch = "riscv64")]
            store_pair!("2: sd {lo}, 0({a})", "3: sd {hi}, 8({a})",
                        "li {ok}, 1", "j 5f", "4: li {ok}, 0");
            #[cfg(target_arch = "loongarch64")]
            store_pair!("2: st.d {lo}, {a}, 0", "3: st.d {hi}, {a}, 8",
                        "addi.d {ok}, $zero, 1", "b 5f", "4: addi.d {ok}, $zero, 0");
            return ok != 0;
        }
        for (i, chunk) in src.chunks_exact(8).enumerate() {
            let ok: usize;
            let word = u64::from_ne_bytes(chunk.try_into().unwrap());
            // SAFETY: the user word is aligned and entirely within the
            // checked range. On a failed store, the fixup reports a miss.
            macro_rules! store {
                ($op:literal, $success:literal, $jump:literal, $fault:literal) => {
                    unsafe {
                        core::arch::asm!(
                            $op, $success, $jump, $fault, "4:",
                            ".pushsection __ex_table, \"a\"", ".balign 8",
                            ".quad 2b, 3b", ".popsection",
                            addr = in(reg) dst.addr() + i * 8, word = in(reg) word,
                            ok = lateout(reg) ok, options(nostack),
                        );
                    }
                }
            }
            #[cfg(target_arch = "riscv64")]
            store!("2: sd {word}, 0({addr})", "li {ok}, 1", "j 4f", "3: li {ok}, 0");
            #[cfg(target_arch = "loongarch64")]
            store!("2: st.d {word}, {addr}, 0", "addi.d {ok}, $zero, 1", "b 4f", "3: addi.d {ok}, $zero, 0");
            if unlikely(ok == 0) { return false; }
        }
        return true;
    }
    write_resident_top_level(dst, src, guard)
}

/// Copy inside an existing, non-sleeping local descriptor transaction.
#[unsafe(link_section = ".text.switch.read.guarded")]
pub(crate) fn read_resident_guarded(
    src: *const u8, dst: &mut [u8], _guard: &kernel_guard::NoPreemptIrqSave,
) -> bool {
    check_access(src.addr(), dst.len()).is_ok()
        && !current().as_thread().is_accessing_user_memory()
        && unsafe { copy_irq_off::<true>(dst.as_mut_ptr(), src, dst.len()) }
}

/// Copy a NUL-terminated resident user string up to `buf.len()` bytes without sleeping.
/// Returns `Some((len, last_slash))` where `len` excludes the NUL byte.
pub(crate) fn read_resident_cstr_guarded(
    src: *const core::ffi::c_char,
    buf: &mut [u8],
    _guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<(usize, Option<usize>)> {
    let addr = src.addr();
    if buf.is_empty()
        || check_access(addr, 1).is_err()
        || current().as_thread().is_accessing_user_memory()
    {
        return None;
    }
    let max_len = buf.len().min(4096 - (addr & 4095));
    if !unsafe { copy_irq_off::<true>(buf.as_mut_ptr(), src.cast(), max_len) } {
        return None;
    }
    let mut sep = None;
    for (i, &b) in buf[..max_len].iter().enumerate() {
        if b == 0 {
            return Some((i, sep));
        }
        if b == b'/' {
            sep = Some(i);
        }
    }
    None
}

/// Store without resolving faults or changing the IRQ state. On a miss,
/// the caller may retry the same bytes only after releasing the local guard.
#[inline]
pub(crate) fn write_resident_guarded(
    dst: *mut u8, src: &[u8], _guard: &kernel_guard::NoPreemptIrqSave,
) -> bool {
    check_access(dst.addr(), src.len()).is_ok()
        && !current().as_thread().is_accessing_user_memory()
        && unsafe { copy_irq_off::<false>(dst, src.as_ptr(), src.len()) }
}

// The kernel slice is valid for len bytes and the user range has been checked.
unsafe fn copy_without_faults<const FROM_USER: bool>(dst: *mut u8, src: *const u8, len: usize) -> bool {
    if current().as_thread().is_accessing_user_memory() { return false; }
    let _guard = IrqSave::new();
    unsafe { copy_irq_off::<FROM_USER>(dst, src, len) }
}

// Same range requirements as copy_without_faults; callers also exclude IRQs
// and nested fault-enabled copies until the exception fixup has returned.
#[inline(always)]
unsafe fn copy_irq_off<const FROM_USER: bool>(dst: *mut u8, src: *const u8, len: usize) -> bool {
    // A naturally aligned user word cannot cross a page boundary. The kernel
    // operand is a byte slice and need not have the same alignment.
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if len == 4 || len == 1 {
        let user = if FROM_USER { src } else { dst.cast_const() };
        if len == 1 || user.addr() & 3 == 0 {
            let ok: usize;
            let mut word: usize = if FROM_USER { 0 } else if len == 1 {
                unsafe { *src as usize }
            } else {
                unsafe { src.cast::<u32>().read_unaligned() as usize }
            };
            macro_rules! user_word {
                ($op:literal, $success:literal, $jump:literal, $fault:literal) => {
                    unsafe {
                        core::arch::asm!(
                            $op, $success, $jump, $fault, "4:",
                            ".pushsection __ex_table, \"a\"", ".balign 8",
                            ".quad 2b, 3b", ".popsection",
                            addr = in(reg) user, word = inout(reg) word,
                            ok = lateout(reg) ok, options(nostack),
                        );
                    }
                }
            }
            #[cfg(target_arch = "riscv64")]
            if len == 1 && FROM_USER {
                user_word!("2: lbu {word}, 0({addr})", "li {ok}, 1", "j 4f", "3: li {ok}, 0");
            } else if len == 1 {
                user_word!("2: sb {word}, 0({addr})", "li {ok}, 1", "j 4f", "3: li {ok}, 0");
            } else if FROM_USER {
                user_word!("2: lw {word}, 0({addr})", "li {ok}, 1", "j 4f", "3: li {ok}, 0");
            } else {
                user_word!("2: sw {word}, 0({addr})", "li {ok}, 1", "j 4f", "3: li {ok}, 0");
            }
            #[cfg(target_arch = "loongarch64")]
            if len == 1 && FROM_USER {
                user_word!("2: ld.bu {word}, {addr}, 0", "addi.d {ok}, $zero, 1", "b 4f", "3: addi.d {ok}, $zero, 0");
            } else if len == 1 {
                user_word!("2: st.b {word}, {addr}, 0", "addi.d {ok}, $zero, 1", "b 4f", "3: addi.d {ok}, $zero, 0");
            } else if FROM_USER {
                user_word!("2: ld.w {word}, {addr}, 0", "addi.d {ok}, $zero, 1", "b 4f", "3: addi.d {ok}, $zero, 0");
            } else {
                user_word!("2: st.w {word}, {addr}, 0", "addi.d {ok}, $zero, 1", "b 4f", "3: addi.d {ok}, $zero, 0");
            }
            if FROM_USER && ok != 0 && len == 1 {
                unsafe { *dst = word as u8 };
            } else if FROM_USER && ok != 0 {
                unsafe { dst.cast::<u32>().write_unaligned(word as u32) };
            }
            return ok != 0;
        }
    }
    unsafe { user_copy(dst, src, len) == 0 }
}

/// The caller must validate a naturally aligned user word and enter the
/// user access scope. Each architecture provides a fault-table fixup.
#[inline(always)]
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
unsafe fn load_user_word(addr: usize) -> AxResult<u64> {
    let word: u64;
    let ok: usize;
    macro_rules! load {
        ($op:literal, $success:literal, $jump:literal, $fault:literal) => {
            // SAFETY: The caller checked alignment and the entire
            // user address range. A fault not handled by the VM
            // resumes at 3 and never consumes the failed load.
            unsafe {
                core::arch::asm!(
                    $op, $success, $jump, $fault, "4:",
                    ".pushsection __ex_table, \"a\"", ".balign 8",
                    ".quad 2b, 3b", ".popsection",
                    addr = in(reg) addr, word = out(reg) word,
                    ok = lateout(reg) ok, options(nostack),
                );
            }
        };
    }
    #[cfg(target_arch = "riscv64")]
    load!("2: ld {word}, 0({addr})", "li {ok}, 1", "j 4f", "3: li {ok}, 0");
    #[cfg(target_arch = "loongarch64")]
    load!("2: ld.d {word}, {addr}, 0", "addi.d {ok}, $zero, 1", "b 4f", "3: addi.d {ok}, $zero, 0");
    if unlikely(ok == 0) {
        return Err(AxError::BadAddress);
    }
    Ok(word)
}

/// Read a short path beginning at byte `leading` of the first checked
/// word. Every aligned load has an exception fixup and stays in one page.
/// Stop before loading the next word if this one contains the terminator.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(always)]
fn copy_path_words<const SPLIT: bool, const N: usize, const RESIDENT: bool>(
    start: usize,
    leading: usize,
    storage: &mut [MaybeUninit<u64>; N],
) -> AxResult<Option<(&str, Option<usize>)>> {
    const HIGH: u64 = 0x8080_8080_8080_8080;
    const ONES: u64 = 0x0101_0101_0101_0101;

    debug_assert!(start & 7 == 0 && leading < 8);
    let mut load = move || {
        let mut high = 0;
        // Replace bytes before the pathname with nonzero ASCII other than
        // slash. They cannot terminate the scan or affect UTF-8 or splitting.
        let mut prefix = (1u64 << (leading * 8)) - 1;
        for (i, slot) in storage.iter_mut().enumerate() {
            let offset = i * 8;
            let raw = unsafe { load_user_word(start + offset)? };
            let word = (raw & !prefix) | (ONES & prefix);
            prefix = 0;
            slot.write(word);

            let nul = word.wrapping_sub(ONES) & !word & HIGH;
            if nul == 0 {
                high |= word;
                continue;
            }
            // Only the lowest marker is significant. Borrow propagation
            // can set additional bits after the actual terminator.
            let before = nul.wrapping_sub(1) & !nul;
            high |= word & before;
            // RV64GC lacks ctz. Sum the byte flags strictly before NUL
            // into the top byte (at most seven ones, so no carries).
            #[cfg(target_arch = "riscv64")]
            let tail = (((before & HIGH) >> 7).wrapping_mul(ONES) >> 56) as usize;
            #[cfg(target_arch = "loongarch64")]
            let tail = nul.trailing_zeros() as usize / 8;
            let len = offset + tail;
            // SAFETY: all words through the one containing NUL were
            // written to the kernel buffer. No user data is read again.
            let bytes = unsafe { slice::from_raw_parts(storage.as_ptr().cast::<u8>(), len) };
            let bytes = &bytes[leading..];
            let path = if high & HIGH == 0 {
                // SAFETY: every byte preceding NUL had its top bit clear.
                unsafe { str::from_utf8_unchecked(bytes) }
            } else {
                str::from_utf8(bytes).map_err(|_| AxError::IllegalBytes)?
            };
            // A repeated directory prefix may contain many slashes. Only
            // locate the last one, working backwards in the kernel snapshot.
            // Mask the partial word before inspecting the initialized prefix.
            let mut separator = None;
            if SPLIT {
                let mut index = i;
                let mut part = word & before;
                loop {
                    let x = part ^ (ONES * u64::from(b'/'));
                    // Exact matches, independent of borrow across bytes.
                    let low = !HIGH;
                    let hits = !((x & low).wrapping_add(low) | x | low);
                    if hits != 0 {
                        #[cfg(target_arch = "riscv64")]
                        let last = {
                            // Fill all byte markers below the highest hit.
                            // The sum fits in one byte even for eight hits.
                            let mut m = hits | (hits >> 8);
                            m |= m >> 16;
                            m |= m >> 32;
                            (((m >> 7).wrapping_mul(ONES) >> 56) as usize) - 1
                        };
                        #[cfg(target_arch = "loongarch64")]
                        let last = 7 - hits.leading_zeros() as usize / 8;
                        separator = Some(index * 8 + last - leading);
                        break;
                    }
                    if index == 0 { break; }
                    index -= 1;
                    // SAFETY: every preceding slot was initialized by the
                    // forward loop before it reached the terminating word.
                    part = unsafe { storage[index].assume_init() };
                }
            }
            return Ok(Some((path, separator)));
        }
        Ok(None)
    };
    // The top-level syscall probe must never resolve a fault with IRQs masked.
    if RESIDENT { load() } else { access_user_memory(load) }
}

/// Read one argument or environment string as an owned value. Use the
/// same checked, fault-recovering word scan as a short pathname. Long
/// values keep the existing growable loader and its maximum length.
pub(crate) fn vm_load_exec_string(ptr: *const c_char) -> AxResult<String> {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    {
        let start = ptr.addr() & !7;
        if check_access(start, 128).is_ok() {
            let mut words = [MaybeUninit::uninit(); 16];
            if let Some((value, _)) =
                copy_path_words::<false, 16, false>(start, ptr.addr() & 7, &mut words)?
            {
                return Ok(String::from(value));
            }
        }
    }
    vm_load_string(ptr)
}

/// Leave the user-access scope before looking up a directory.
pub(crate) fn with_vm_path<R>(
    ptr: *const c_char,
    f: impl FnOnce(&str) -> AxResult<R>,
) -> AxResult<R> {
    with_vm_path_info::<false, _>(ptr, |path, _| f(path))
}

/// Read at most eight naturally aligned words under the current UP guard.
/// Each load has its own exception fixup, including at a page boundary.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[inline(always)]
pub(crate) fn resident_path_reader(
    start: usize, _guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<impl FnMut(usize) -> Option<u64> + '_> {
    if start & 7 != 0 || check_access(start, 64).is_err() { return None; }
    Some(move |i: usize| {
        if i >= 8 { return None; }
        // Only used by Prefix::read_leaf. A fault yields eight 0xff bytes:
        // none can match a UTF-8 prefix, terminate a name, or be accepted
        // as ASCII. A continuation word is only loaded after a NUL-free
        // word, so a fault there cannot turn a partial name into a hit.
        let word: u64;
        // SAFETY: checked the entire aligned range and this word's index.
        // The UP guard remains live and the exception table covers the load.
        macro_rules! probe {
            ($load:literal, $jump:literal, $fault:literal) => {
                unsafe {
                    core::arch::asm!(
                        $load, $jump, $fault, "4:",
                        ".pushsection __ex_table, \"a\"", ".balign 8",
                        ".quad 2b, 3b", ".popsection",
                        addr = in(reg) start + 8 * i,
                        word = out(reg) word,
                        options(nostack),
                    );
                }
            };
        }
        #[cfg(target_arch = "riscv64")]
        probe!("2: ld {word}, 0({addr})", "j 4f", "3: li {word}, -1");
        #[cfg(target_arch = "loongarch64")]
        probe!("2: ld.d {word}, {addr}, 0", "b 4f", "3: addi.d {word}, $zero, -1");
        Some(word)
    })
}

/// Fast aligned path reader for nonblocking `try_irq_off` syscalls.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn with_resident_path_words<R>(
    ptr: *const c_char,
    _guard: &kernel_guard::NoPreemptIrqSave,
    f: impl FnOnce(&str, Option<usize>) -> Option<R>,
) -> Option<R> {
    debug_assert!(!current().as_thread().is_accessing_user_memory());
    if ptr.addr() & 7 != 0 || check_access(ptr.addr(), 64).is_err() {
        return None;
    }
    let mut words = [MaybeUninit::uninit(); 8];
    let (path, sep) = copy_path_words::<true, 8, true>(ptr.addr(), 0, &mut words).ok()??;
    f(path, sep)
}

/// When requested, capture the last separator in the same aligned loads
/// as the NUL terminator. The fallback scans the kernel snapshot only.
pub(crate) fn with_vm_path_info<const SPLIT: bool, R>(
    ptr: *const c_char,
    f: impl FnOnce(&str, Option<usize>) -> AxResult<R>,
) -> AxResult<R> {
    #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
    if check_access(ptr.addr() & !7, 128).is_ok() {
        // The aligned-down word lies on the same page as the first byte.
        // Validate the full load range including the masked prefix above.
        let mut words = [MaybeUninit::uninit(); 16];
        if let Some((path, separator)) =
            copy_path_words::<SPLIT, 16, false>(ptr.addr() & !7, ptr.addr() & 7, &mut words)?
        {
            return f(path, separator);
        }
    }
    with_vm_string(ptr, |path| f(path, if SPLIT { path.rfind('/') } else { None }))
}

/// Load short paths on the stack, including paths straddling a page boundary.
pub fn with_vm_string<R>(
    ptr: *const c_char,
    f: impl FnOnce(&str) -> AxResult<R>,
) -> AxResult<R> {
    // Keep short pathname copies aligned for word-sized prefix comparisons.
    #[repr(align(8))]
    struct Buffer([u8; 128]);
    let mut storage = Buffer([0; 128]);
    let buf = &mut storage.0;
    let mut used = 0;
    while used < buf.len() {
        let start = ptr.addr().wrapping_add(used);
        let n = (PAGE_SIZE_4K - (start & (PAGE_SIZE_4K - 1))).min(buf.len() - used);
        check_access(start, n)?;
        let failed = access_user_memory(|| unsafe {
            user_copy(buf[used..].as_mut_ptr(), start as *const u8, n)
        });
        if failed != 0 { break; }
        if let Some(nul) = buf[used..used + n].iter().position(|&b| b == 0) {
            let s = core::str::from_utf8(&buf[..used + nul]).map_err(|_| AxError::IllegalBytes)?;
            return f(s);
        }
        used += n;
    }
    f(&vm_load_string(ptr)?)
}

#[allow(dead_code)]
struct Vm(IrqSave);

/// Briefly checks if the given memory region is valid user memory.
pub fn check_access(start: usize, len: usize) -> VmResult {
    const USER_SPACE_END: usize = USER_SPACE_BASE + USER_SPACE_SIZE;
    let ok = (USER_SPACE_BASE..USER_SPACE_END).contains(&start) && (USER_SPACE_END - start) >= len;
    if unlikely(!ok) {
        Err(VmError::AccessDenied)
    } else {
        Ok(())
    }
}

#[extern_trait]
unsafe impl VmIo for Vm {
    fn new() -> Self {
        Self(IrqSave::new())
    }

    fn read(&mut self, start: usize, buf: &mut [MaybeUninit<u8>]) -> VmResult {
        check_access(start, buf.len())?;
        let failed_at = access_user_memory(|| unsafe {
            user_copy(buf.as_mut_ptr() as *mut _, start as _, buf.len())
        });
        if unlikely(failed_at != 0) {
            Err(VmError::AccessDenied)
        } else {
            Ok(())
        }
    }

    fn write(&mut self, start: usize, buf: &[u8]) -> VmResult {
        check_access(start, buf.len())?;
        let failed_at = access_user_memory(|| unsafe {
            user_copy(start as _, buf.as_ptr() as *const _, buf.len())
        });
        if unlikely(failed_at != 0) {
            Err(VmError::AccessDenied)
        } else {
            Ok(())
        }
    }
}

/// A single resident create burst may read the same user range many times.
/// Only the suffix backed by the permanent read-only zero frame is reusable.
#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
#[derive(Default)]
pub(crate) struct BurstZeroes {
    start: usize,
    len: usize,
    scan: usize,
}

#[cfg(all(any(target_arch = "riscv64", target_arch = "loongarch64"), not(feature = "profile")))]
impl BurstZeroes {
    /// # Safety
    /// Keep this proof local to a single IRQ-off UP return loop. Discard it
    /// before servicing a fault, changing any mapping or switching tasks.
    #[inline]
    pub(crate) unsafe fn check(
        &mut self, start: usize, len: usize, guard: &kernel_guard::NoPreemptIrqSave,
    ) -> Option<usize> {
        let mut scan = len;
        let checked = if (PAGE_SIZE_4K..=16 * 1024).contains(&len) && len & 127 == 0 && start & 7 == 0 {
            if self.start != start || self.len != len {
                check_access(start, len).ok()?;
                let curr = current();
                let memory = curr.as_thread().proc_data.memory.read();
                let space = memory.aspace.try_lock()?;
                let prefix = space.zero_scan_prefix(start, len);
                // Round into the proven suffix, within the original request.
                self.scan = if prefix == 0 { 0 } else { prefix.max(512).next_multiple_of(128) };
                self.start = start;
                self.len = len;
            }
            scan = self.scan;
            true
        } else if self.start == start && self.len == len {
            true
        } else {
            check_access(start, len).ok()?;
            self.start = start;
            self.len = len;
            self.scan = len;
            true
        };
        if scan != 0 {
            // Writable pages, including the partial first page, are checked
            // every time. A failed load or nonzero byte retries normal write.
            let mut buf = VmBytes::new(start as *const u8, scan);
            if checked {
                buf.scan_zeroes::<true, false>(16 * 1024)?;
            } else {
                buf.take_resident_zeroes(guard)?;
            }
        }
        Some(len)
    }

    #[inline(always)]
    pub(crate) fn last_scan_len(&self) -> usize {
        self.scan
    }

    #[inline(always)]
    pub(crate) fn can_asm_zero_scan() -> bool {
        #[cfg(target_arch = "loongarch64")]
        {
            // Populated on the first `scan_zeroes` call; 2 means LASX is supported.
            HAS_LASX_CACHE.load(core::sync::atomic::Ordering::Relaxed) == 2
        }
        #[cfg(not(target_arch = "loongarch64"))]
        {
            true
        }
    }
}

#[cfg(all(target_arch = "loongarch64", any(target_arch = "riscv64", target_arch = "loongarch64")))]
static HAS_LASX_CACHE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// A read-only buffer in the VM's memory.
///
/// It implements the `axio::Read` trait, allowing it to be used with other I/O
/// operations.
pub struct VmBytes {
    /// The pointer to the start of the buffer in the VM's memory.
    pub ptr: *const u8,
    /// The length of the buffer.
    pub len: usize,
}

impl VmBytes {
    /// Consume a complete zero-filled range, or leave the cursor untouched.
    /// The ordinary copy handles nonzero data, faults and partial writes.
    pub(crate) fn take_zeroes(&mut self, limit: usize) -> Option<usize> {
        self.scan_zeroes::<false, true>(limit)
    }

    /// A miss leaves every byte for the normal path, including on a page
    /// fault. Only use at the top-level UP boundary with interrupts masked.
    #[inline]
    pub(crate) fn take_resident_zeroes(
        &mut self, guard: &kernel_guard::NoPreemptIrqSave,
    ) -> Option<usize> {
        let _ = guard;
        debug_assert!(!current().as_thread().is_accessing_user_memory());
        self.scan_zeroes::<true, true>(16 * 1024)
    }

    fn scan_zeroes<const RESIDENT: bool, const CHECK_BOUNDS: bool>(&mut self, limit: usize) -> Option<usize> {
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        {
            let start = self.ptr.addr();
            let len = self.len;
            if len < 512 || len > limit || len & 63 != 0 || start & 7 != 0 {
                return None;
            }
            if CHECK_BOUNDS {
                check_access(start, len).ok()?;
            }
            #[cfg(target_arch = "loongarch64")]
            {
                use core::sync::atomic::Ordering;
                let mut has_lasx = HAS_LASX_CACHE.load(Ordering::Relaxed);
                if has_lasx == 0 {
                    let v: usize;
                    unsafe {
                        core::arch::asm!(
                            "li.w {tmp}, 2",
                            "cpucfg {tmp}, {tmp}",
                            "andi {tmp}, {tmp}, 0x80",
                            tmp = out(reg) v,
                            options(nomem, nostack),
                        );
                    }
                    has_lasx = if v != 0 { 2 } else { 1 };
                    HAS_LASX_CACHE.store(has_lasx, Ordering::Relaxed);
                }
                if has_lasx == 2 {
                    let _irq = kernel_guard::NoPreemptIrqSave::new();
                    // Only aligned vectors in the middle. The scalar edges
                    // together contain at most four words. Resolve any faults
                    // on the normal write path after releasing the IRQ guard.
                    let first = (start + 31) & !31;
                    let end = (start + len) & !31;
                    let bulk_end = first + ((end - first) & !127);
                    for addr in (start..first).step_by(8).chain((end..start + len).step_by(8)) {
                        // SAFETY: aligned, previously checked user range. A
                        // failed load takes the exception-table fixup.
                        if unsafe { load_user_word(addr) }.ok()? != 0 { return None; }
                    }
                    let zero = {
                        let bits: usize;
                        // SAFETY: IRQs/preemption are disabled; we save/restore
                        // $xr0..$xr4 and EUEN, and every xvld has an __ex_table entry.
                        unsafe {
                            core::arch::asm!(
                                "csrrd {euen}, 0x2",
                                "ori {tmp}, {euen}, 0x7",
                                "beq {euen}, {tmp}, 10f",
                                "csrwr {tmp}, 0x2",
                                "10:",
                                "addi.d $sp, $sp, -160",
                                "xvst $xr0, $sp, 0",
                                "xvst $xr1, $sp, 32",
                                "xvst $xr2, $sp, 64",
                                "xvst $xr3, $sp, 96",
                                "xvst $xr4, $sp, 128",
                                "xvxor.v $xr4, $xr4, $xr4",
                                "2:",
                                "3: xvld $xr0, {addr}, 0",
                                "4: xvld $xr1, {addr}, 32",
                                "5: xvld $xr2, {addr}, 64",
                                "6: xvld $xr3, {addr}, 96",
                                "xvor.v $xr0, $xr0, $xr1",
                                "xvor.v $xr2, $xr2, $xr3",
                                "xvor.v $xr0, $xr0, $xr2",
                                "xvor.v $xr4, $xr4, $xr0",
                                "addi.d {addr}, {addr}, 128",
                                "bne {addr}, {bulk_end}, 2b",
                                "beq {addr}, {end}, 13f",
                                "12: xvld $xr0, {addr}, 0",
                                "xvor.v $xr4, $xr4, $xr0",
                                "addi.d {addr}, {addr}, 32",
                                "bne {addr}, {end}, 12b",
                                "13:",
                                "xvpickve2gr.d {bits}, $xr4, 0",
                                "xvpickve2gr.d {tmp}, $xr4, 1",
                                "or {bits}, {bits}, {tmp}",
                                "xvpickve2gr.d {tmp}, $xr4, 2",
                                "or {bits}, {bits}, {tmp}",
                                "xvpickve2gr.d {tmp}, $xr4, 3",
                                "or {bits}, {bits}, {tmp}",
                                "b 8f",
                                "7: addi.d {bits}, $zero, 1",
                                "8:",
                                "xvld $xr0, $sp, 0",
                                "xvld $xr1, $sp, 32",
                                "xvld $xr2, $sp, 64",
                                "xvld $xr3, $sp, 96",
                                "xvld $xr4, $sp, 128",
                                "addi.d $sp, $sp, 160",
                                "ori {tmp}, {euen}, 0x7",
                                "beq {euen}, {tmp}, 11f",
                                "csrwr {euen}, 0x2",
                                "11:",
                                ".pushsection __ex_table, \"a\"",
                                ".balign 8",
                                ".quad 3b, 7b",
                                ".quad 4b, 7b",
                                ".quad 5b, 7b",
                                ".quad 6b, 7b",
                                ".quad 12b, 7b",
                                ".popsection",
                                addr = inout(reg) first => _,
                                bulk_end = in(reg) bulk_end,
                                end = in(reg) end,
                                bits = out(reg) bits,
                                tmp = out(reg) _,
                                euen = out(reg) _,
                            );
                        }
                        bits == 0
                    };
                    if zero {
                        self.ptr = self.ptr.wrapping_add(len);
                        self.len = 0;
                        return Some(len);
                    }
                    return None;
                }
            }
            #[cfg(target_arch = "riscv64")]
            if len & 127 == 0 {
                // LASX already scans four vectors at once. On RV64, prove
                // zero suffixes in O(pages) before the scalar loop. Rounding
                // up only rereads verified bytes inside the original input.
                let mut scan_len = len;
                if RESIDENT && axtask::SINGLE_CPU && len >= PAGE_SIZE_4K {
                    let curr = current();
                    let memory = curr.as_thread().proc_data.memory.read();
                    if let Some(space) = memory.aspace.try_lock() {
                        scan_len = space.zero_scan_prefix(start, len).next_multiple_of(128);
                    }
                }
                let scan = || {
                    let bits: usize;
                    // SAFETY: each iteration consumes 128 aligned bytes with
                    // __ex_table protection on every load; a fault sets bits = 1.
                    unsafe {
                        core::arch::asm!(
                            "2:",
                            ".irp off, 0,8,16,24,32,40,48,56,64,72,80,88,96,104,112,120",
                            "3: ld {word}, \\off({addr})",
                            "or {bits}, {bits}, {word}",
                            ".pushsection __ex_table, \"a\"",
                            ".balign 8",
                            ".quad 3b, 4f",
                            ".popsection",
                            ".endr",
                            "bnez {bits}, 5f",
                            "addi {addr}, {addr}, 128",
                            "bne {addr}, {end}, 2b",
                            "j 5f",
                            "4: li {bits}, 1",
                            "5:",
                            bits = inout(reg) 0usize => bits,
                            word = out(reg) _,
                            addr = inout(reg) start => _,
                            end = in(reg) start + scan_len,
                            options(nostack),
                        );
                    }
                    bits == 0
                };
                let zero = if scan_len == 0 {
                    true
                } else if RESIDENT {
                    scan()
                } else {
                    access_user_memory(scan)
                };
                if zero {
                    self.ptr = self.ptr.wrapping_add(len);
                    self.len = 0;
                    return Some(len);
                }
                return None;
            }
            let scan = || {
                let bits: usize;
                macro_rules! scan {
                    ($load:literal, $addi:literal, $jump:literal, $fault:literal) => {
                        // SAFETY: each iteration consumes 32 aligned bytes
                        // at both ends of the checked range. Every load has
                        // a fixup. Either nonzero half ends the scan.
                        unsafe {
                            core::arch::asm!(
                                "2:", concat!($addi, " {end}, {end}, -32"),
                                ".irp base, {addr}, {end}", ".irp off, 0,8,16,24",
                                $load, "or {bits}, {bits}, {word}",
                                ".pushsection __ex_table, \"a\"", ".balign 8",
                                ".quad 3b, 4f", ".popsection", ".endr",
                                "bnez {bits}, 5f", ".endr",
                                concat!($addi, " {addr}, {addr}, 32"),
                                "bne {addr}, {end}, 2b", $jump, $fault, "5:",
                                bits = inout(reg) 0usize => bits, word = out(reg) _,
                                addr = inout(reg) start => _, end = inout(reg) start + len => _,
                                options(nostack),
                            );
                        }
                    };
                }
                #[cfg(target_arch = "riscv64")]
                scan!("3: ld {word}, \\off(\\base)", "addi", "j 5f", "4: li {bits}, 1");
                #[cfg(target_arch = "loongarch64")]
                scan!(
                    "3: ld.d {word}, \\base, \\off", "addi.d", "b 5f", "4: addi.d {bits}, $zero, 1"
                );
                bits == 0
            };
            let zero = if RESIDENT { scan() } else { access_user_memory(scan) };
            if zero {
                self.ptr = self.ptr.wrapping_add(len);
                self.len = 0;
                return Some(len);
            }
        }
        None
    }

    /// Creates a new `VmBytes` from a raw pointer and a length.
    pub fn new(ptr: *const u8, len: usize) -> Self {
        Self { ptr, len }
    }

    /// Casts the `VmBytes` to a mutable `VmBytesMut`.
    pub fn cast_mut(&self) -> VmBytesMut {
        VmBytesMut::new(self.ptr as *mut u8, self.len)
    }
}

impl Read for VmBytes {
    /// Reads bytes from the VM's memory into the provided buffer.
    fn read(&mut self, buf: &mut [u8]) -> axio::Result<usize> {
        let len = self.len.min(buf.len());
        vm_read_slice(self.ptr, unsafe {
            transmute::<&mut [u8], &mut [MaybeUninit<u8>]>(&mut buf[..len])
        })?;
        self.ptr = self.ptr.wrapping_add(len);
        self.len -= len;
        Ok(len)
    }
}

impl IoBuf for VmBytes {
    fn read_offset_mod8(&self) -> Option<usize> { Some(self.ptr.addr() & 7) }

    fn user_slice(&self) -> Option<(usize, usize)> {
        Some((self.ptr.addr(), self.len))
    }

    fn advance_user(&mut self, n: usize) {
        self.ptr = self.ptr.wrapping_add(n);
        self.len -= n;
    }

    fn remaining(&self) -> usize {
        self.len
    }
}

/// A mutable buffer in the VM's memory.
///
/// It implements the `axio::Write` trait, allowing it to be used with other I/O
/// operations.
pub struct VmBytesMut {
    /// The pointer to the start of the buffer in the VM's memory.
    pub ptr: *mut u8,
    /// The length of the buffer.
    pub len: usize,
}

impl VmBytesMut {
    /// Creates a new `VmBytesMut` from a raw pointer and a length.
    pub fn new(ptr: *mut u8, len: usize) -> Self {
        Self { ptr, len }
    }

    /// Casts the `VmBytesMut` to a read-only `VmBytes`.
    pub fn cast_const(&self) -> VmBytes {
        VmBytes::new(self.ptr, self.len)
    }
}

impl Write for VmBytesMut {
    /// Writes bytes from the provided buffer into the VM's memory.
    fn write(&mut self, buf: &[u8]) -> axio::Result<usize> {
        let len = self.len.min(buf.len());
        vm_write_slice(self.ptr, &buf[..len])?;
        self.ptr = self.ptr.wrapping_add(len);
        self.len -= len;
        Ok(len)
    }

    /// Flushes the buffer. This is a no-op for `VmBytesMut`.
    fn flush(&mut self) -> axio::Result {
        Ok(())
    }
}

impl IoBufMut for VmBytesMut {
    unsafe fn write_staged_pages(&mut self, pages: &[&[u8]]) -> Option<axio::Result<usize>> {
        if !axtask::SINGLE_CPU || !(3..=33).contains(&pages.len())
            || axtask::future::has_realtime_timer()
        {
            return self.write_page_batch(pages);
        }
        let offset = self.ptr.addr() & (PAGE_SIZE_4K - 1);
        let head = usize::from(offset != 0);
        if head != 0 && pages[0].len() != PAGE_SIZE_4K - offset {
            return self.write_page_batch(pages);
        }
        // A full frame-sized slice must be aligned by the caller's contract.
        let whole = pages[head..].iter().take_while(|p| p.len() == PAGE_SIZE_4K).count();
        if whole < 2 {
            return self.write_page_batch(pages);
        }
        let len = pages.iter().try_fold(0usize, |sum, page| sum.checked_add(page.len()))?;
        if len > self.len || check_access(self.ptr.addr(), len).is_err() { return None; }

        // Commit the prefix first. After any successful write, only report
        // bytes actually consumed, even if the suffix faults.
        let mut done = 0;
        if head != 0 {
            match self.write_page_batch(&pages[..head]) {
                Some(Ok(n)) if n == pages[0].len() => done = n,
                partial => return partial,
            }
        }
        let mapped = {
            let curr = current();
            let mem = curr.as_thread().proc_data.memory();
            let mut count = 0;
            if let Some(mut space) = mem.aspace.try_lock() {
                // SAFETY: the caller pins the full frames throughout remapping.
                count = unsafe {
                    space.map_staged_rx(VirtAddr::from(self.ptr.addr()), &pages[head..head + whole])
                };
            }
            count
        };
        self.advance_direct_rx(mapped * PAGE_SIZE_4K);
        done += mapped * PAGE_SIZE_4K;
        if head + mapped == pages.len() {
            return Some(Ok(done));
        }
        // No address space lock across a potentially faulting copy.
        match self.write_page_batch(&pages[head + mapped..]) {
            Some(Ok(n)) => Some(Ok(done + n)),
            _ if done != 0 => Some(Ok(done)),
            other => other,
        }
    }

    fn write_page_batch(&mut self, pages: &[&[u8]]) -> Option<axio::Result<usize>> {
        let len = pages.iter().try_fold(0usize, |sum, page| sum.checked_add(page.len()))?;
        if len > self.len || check_access(self.ptr.addr(), len).is_err() { return None; }
        let _guard = IrqSave::new();
        let copied = access_user_memory(|| {
            let mut n = 0;
            let mut i = 0;
            while i < pages.len() {
                let start = pages[i].as_ptr();
                let mut run = pages[i].len();
                let mut j = i + 1;
                while j < pages.len() && pages[j].as_ptr() == start.wrapping_add(run) {
                    run += pages[j].len();
                    j += 1;
                }
                let left = unsafe { user_copy(self.ptr.wrapping_add(n), start, run) };
                n += run - left;
                if left != 0 {
                    break;
                }
                i = j;
            }
            n
        });
        self.ptr = self.ptr.wrapping_add(copied);
        self.len -= copied;
        Some(if copied == 0 && len != 0 { Err(AxError::BadAddress) } else { Ok(copied) })
    }

    fn write_offset_mod8(&self) -> Option<usize> { Some(self.ptr.addr() & 7) }

    fn direct_rx_target(&self) -> Option<(usize, usize)> {
        (self.len >= 4096 && check_access(self.ptr.addr(), self.len).is_ok())
            .then_some((self.ptr.addr(), self.len))
    }

    fn advance_direct_rx(&mut self, n: usize) {
        self.ptr = self.ptr.wrapping_add(n);
        self.len -= n;
    }

    fn remaining_mut(&self) -> usize {
        self.len
    }
}

/// Fast ID-keyed variant of `matches_staged` for immutable `CowFrames`.
pub fn matches_staged_id(batch_id: u64, va: usize, frames: &[usize], rx: bool) -> bool {
    if !axtask::SINGLE_CPU || !(3..=33).contains(&frames.len())
        || !va.is_multiple_of(PAGE_SIZE_4K) || axtask::future::has_realtime_timer()
        || check_access(va, frames.len() * PAGE_SIZE_4K).is_err()
    {
        return false;
    }
    let curr = current();
    // UP only: borrow through the bounded, nonblocking page check.
    let mem = curr.as_thread().proc_data.memory.read();
    let Some(mut space) = mem.aspace.try_lock() else { return false };
    space.matches_staged_id(batch_id, VirtAddr::from(va), frames, rx)
}

/// Confirm that a whole user buffer aliases the immutable queued pages.
/// Called with the stream lock held, so never block on the address space.
pub fn matches_staged(va: usize, frames: &[usize], rx: bool) -> bool {
    if !axtask::SINGLE_CPU || !(3..=33).contains(&frames.len())
        || !va.is_multiple_of(PAGE_SIZE_4K) || axtask::future::has_realtime_timer()
        || check_access(va, frames.len() * PAGE_SIZE_4K).is_err()
    {
        return false;
    }
    let curr = current();
    // UP only: borrow through the bounded, nonblocking page check.
    let mem = curr.as_thread().proc_data.memory.read();
    let Some(mut space) = mem.aspace.try_lock() else { return false };
    space.matches_staged(VirtAddr::from(va), frames, rx)
}

/// Stages resident private 4K COW pages from the current task for zero-copy loopback TX.
pub fn stage_tx_pages(va: usize, len: usize, out: &mut alloc::vec::Vec<usize>) -> usize {
    if len < 16384 || check_access(va, len).is_err() {
        return 0;
    }
    let curr = current();
    let mem = curr.as_thread().proc_data.memory();
    let Some(mut aspace) = mem.aspace.try_lock() else {
        return 0;
    };
    aspace.stage_tx_pages(va, len, out)
}

/// Releases staged COW frames when consumed or dropped.
pub fn release_tx_pages(frames: &[usize]) {
    for &pa in frames {
        crate::mm::aspace::AddrSpace::release_tx_frame(memory_addr::PhysAddr::from(pa));
    }
}

/// Translates a physical frame address to a kernel linear-map read pointer.
pub fn phys_frame_ptr(pa: usize) -> *const u8 {
    axhal::mem::phys_to_virt(memory_addr::PhysAddr::from(pa)).as_ptr()
}

/// Copies directly into `reader`'s resident writable user pages when `reader`
/// belongs to a different address space from the current task.
pub fn direct_rx_copy(
    reader: &axtask::AxTaskRef,
    va: usize,
    len: usize,
    read_src: &mut dyn FnMut(&mut [u8]) -> AxResult<usize>,
) -> Option<AxResult<usize>> {
    use crate::task::AsThread;

    let rx_mem = reader.try_as_thread()?.proc_data.memory();
    let curr_mem = axtask::current().try_as_thread()?.proc_data.memory();
    if alloc::sync::Arc::ptr_eq(&rx_mem, &curr_mem) || check_access(va, len).is_err() {
        return None;
    }
    let aspace = rx_mem.aspace.try_lock()?;
    let mut copied = 0usize;
    let mut err = None;
    while copied < len {
        let cur_va = memory_addr::VirtAddr::from(va + copied);
        let Some((start_pa, mut run_len)) = aspace.query_user_writable(cur_va) else {
            break;
        };
        run_len = run_len.min(len - copied);
        let mut next_pa = start_pa.as_usize() + run_len;
        while copied + run_len < len {
            let next_va = memory_addr::VirtAddr::from(va + copied + run_len);
            let Some((pa, avail)) = aspace.query_user_writable(next_va) else {
                break;
            };
            if pa.as_usize() != next_pa {
                break;
            }
            let take = avail.min(len - copied - run_len);
            run_len += take;
            next_pa += take;
        }
        let dst = unsafe {
            core::slice::from_raw_parts_mut(
                axhal::mem::phys_to_virt(start_pa).as_mut_ptr(),
                run_len,
            )
        };
        match read_src(dst) {
            Ok(0) => break,
            Ok(n) => {
                copied += n;
                if n < run_len {
                    break;
                }
            }
            Err(e) => {
                if copied == 0 {
                    err = Some(e);
                }
                break;
            }
        }
    }
    if let Some(e) = err {
        Some(Err(e))
    } else if copied > 0 {
        Some(Ok(copied))
    } else {
        None
    }
}
