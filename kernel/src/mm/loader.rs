//! User address space management.

use alloc::{borrow::ToOwned, string::String, vec, vec::Vec};
use core::{cell::RefCell, ffi::CStr, iter};

use axerrno::{AxError, AxResult};
use axfs::{CachedFile, FS_CONTEXT};
use axfs_ng_vfs::Location;
use axhal::{
    mem::virt_to_phys,
    paging::{MappingFlags, PageSize},
};
use axsync::Mutex;
use kernel_elf_parser::{
    AuxEntry, AuxType, ELFHeaders, ELFHeadersBuilder, ELFParser, app_stack_region,
};
use memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr};
use ouroboros::self_referencing;
use smallvec::SmallVec;
use uluru::LRUCache;

use crate::{
    config::{USER_SPACE_BASE, USER_SPACE_SIZE},
    mm::aspace::{
        AddrSpace, Backend, ELF_WS_RO_CAP, ELF_WS_RW_CAP, ElfEntryPage, ElfLoadSource, ElfPages,
        ElfWsPage, SharedElfWorkingSet, install_elf_ro_ws, install_elf_rw_ws,
    },
};

/// Creates a new empty user address space.
pub fn new_user_aspace_empty() -> AxResult<AddrSpace> {
    AddrSpace::new_empty(VirtAddr::from_usize(USER_SPACE_BASE), USER_SPACE_SIZE)
}

/// If the target architecture requires it, the kernel portion of the address
/// space will be copied to the user address space.
pub fn copy_from_kernel(_aspace: &mut AddrSpace) -> AxResult {
    #[cfg(not(any(target_arch = "aarch64", target_arch = "loongarch64")))]
    {
        // ARMv8 (aarch64) and LoongArch64 use separate page tables for user space
        // (aarch64: TTBR0_EL1, LoongArch64: PGDL), so there is no need to copy the
        // kernel portion to the user page table.
        let kspace = axmm::kernel_aspace().lock();
        _aspace.page_table_mut().cursor().copy_from(
            kspace.page_table(),
            kspace.base(),
            kspace.size(),
        );
    }
    Ok(())
}

/// Map the signal trampoline to the user address space.
pub fn map_trampoline(aspace: &mut AddrSpace) -> AxResult {
    let signal_trampoline_paddr =
        virt_to_phys(starry_signal::arch::signal_trampoline_address().into());
    aspace.map_linear(
        crate::config::SIGNAL_TRAMPOLINE.into(),
        signal_trampoline_paddr,
        PAGE_SIZE_4K,
        MappingFlags::READ | MappingFlags::EXECUTE | MappingFlags::USER,
    )?;
    Ok(())
}

fn mapping_flags(flags: xmas_elf::program::Flags) -> MappingFlags {
    let mut mapping_flags = MappingFlags::USER;
    if flags.is_read() {
        mapping_flags |= MappingFlags::READ;
    }
    if flags.is_write() {
        mapping_flags |= MappingFlags::WRITE;
    }
    if flags.is_execute() {
        mapping_flags |= MappingFlags::EXECUTE;
    }
    mapping_flags
}

/// Map the elf file to the user address space.
///
/// # Arguments
/// - `uspace`: The address space of the user app.
/// - `elf`: The elf file.
///
/// # Returns
/// - The entry point of the user app.
fn map_elf<'a>(
    uspace: &mut AddrSpace,
    base: usize,
    entry: &'a ElfCacheEntry,
    static_exec: bool,
) -> AxResult<ELFParser<'a>> {
    let elf_parser = ELFParser::new(entry.borrow_elf(), base).map_err(|_| AxError::InvalidData)?;
    let cache = entry.borrow_cache();

    let ws = entry.borrow_ws();
    let (warm, ro_ws, rw_ws) = {
        let mut guard = ws.lock();
        let warm = guard.exec_count >= 1;
        guard.exec_count = guard.exec_count.saturating_add(1);
        let ro: SmallVec<[ElfWsPage; ELF_WS_RO_CAP]> = SmallVec::from_slice(&guard.ro_pages);
        let rw: SmallVec<[ElfWsPage; ELF_WS_RW_CAP]> = SmallVec::from_slice(&guard.rw_pages);
        (warm, ro, rw)
    };

    struct LoadSeg {
        seg_start: usize,
        page_start: usize,
        page_end: usize,
        file_offset: u64,
        file_end: u64,
        flags: MappingFlags,
        ro_shared: bool,
    }
    let mut segs: SmallVec<[LoadSeg; 8]> = SmallVec::new();

    for ph in elf_parser
        .headers()
        .ph
        .iter()
        .filter(|ph| ph.get_type() == Ok(xmas_elf::program::Type::Load))
    {
        let vaddr = ph.virtual_addr as usize + elf_parser.base();
        debug!(
            "Mapping ELF segment: [{:#x?}, {:#x?}) flags: {}",
            vaddr,
            vaddr + ph.mem_size as usize,
            ph.flags
        );
        let seg_pad = vaddr.align_offset_4k();
        assert_eq!(seg_pad, ph.offset as usize % PAGE_SIZE_4K);

        let seg_align_size =
            (ph.mem_size as usize + seg_pad + PAGE_SIZE_4K - 1) & !(PAGE_SIZE_4K - 1);
        let seg_start = VirtAddr::from_usize(vaddr);
        let seg_flags = mapping_flags(ph.flags);
        let ro_shared = !ph.flags.is_write() && seg_pad == 0;

        // Each slot is indexed by PT_LOAD order in the immutable headers.
        // The alignment check above ties ro_shared to the file offset.
        let backend = Backend::new_elf_cow(
            seg_start,
            entry.borrow_sources().get(segs.len()),
            cache,
            (ph.offset, ph.offset + ph.file_size),
            ws,
            ro_shared.then(|| entry.borrow_pages()),
        );
        uspace.map(
            seg_start.align_down_4k(),
            seg_align_size,
            seg_flags,
            false,
            backend,
        )?;
        segs.push(LoadSeg {
            seg_start: vaddr,
            page_start: seg_start.align_down_4k().as_usize(),
            page_end: seg_start.align_down_4k().as_usize() + seg_align_size,
            file_offset: ph.offset,
            file_end: ph.offset + ph.file_size,
            flags: seg_flags,
            ro_shared,
        });

        let pc = elf_parser.entry();
        if !warm
            && (!cfg!(target_arch = "loongarch64")
                || !static_exec
                || (pc & !0x3fff) < vaddr
                || ((pc & !0x3fff) - vaddr).saturating_add(16384) > ph.file_size as usize)
            && ph.flags.is_execute()
            && !ph.flags.is_write()
            && pc.checked_sub(vaddr).is_some_and(|off| (off as u64) < ph.file_size)
        {
            let first = VirtAddr::from_usize(pc).align_down_4k();
            let mut slots = entry.borrow_entry_page().borrow_mut();
            for (index, slot) in slots.iter_mut().enumerate() {
                let page = first + index * PAGE_SIZE_4K;
                // The entry may be in a partial leading group. Leave the next
                // complete group to the block cache, including its first page.
                #[cfg(target_arch = "loongarch64")]
                if page.as_usize() >> 14 != first.as_usize() >> 14 {
                    break;
                }
                if page.as_usize().saturating_sub(vaddr) as u64 >= ph.file_size {
                    break;
                }
                // The aligned ELF prefault may already cover the entry.
                // Do not build a second private copy of the same snapshot.
                if uspace.page_table().query(page).is_ok() {
                    continue;
                }
                let start = vaddr.max(page.as_usize());
                let pad = start - page.as_usize();
                let file_offset = ph.offset + (start - vaddr) as u64;
                let bytes = (ph.file_size - (start - vaddr) as u64).min((PAGE_SIZE_4K - pad) as u64);
                // Do not fault in a cold page or expose bytes beyond a shortened file.
                let mut installed = false;
                cache.with_resident_snapshot(file_offset, bytes as usize, |id, data| {
                    installed = ElfEntryPage::install(
                        slot,
                        (id, file_offset),
                        data,
                        pad,
                        page,
                        seg_flags,
                        &mut uspace.page_table_mut().cursor(),
                    )
                    .is_ok();
                });
                if installed {
                    ws.lock().record_ro(page.as_usize());
                }
            }
        }
    }

    if warm && (!ro_ws.is_empty() || !rw_ws.is_empty()) {
        let mut pt = uspace.page_table_mut().cursor();
        let pages = entry.borrow_pages();
        let mut i = 0usize;
        while i < ro_ws.len() {
            let start = ro_ws[i].vaddr;
            if let Some(seg) = segs
                .iter()
                .find(|s| s.ro_shared && start >= s.page_start && start < s.page_end)
            {
                let mut count = 1usize;
                while i + count < ro_ws.len() {
                    let next = ro_ws[i + count].vaddr;
                    if next == start + count * PAGE_SIZE_4K && next < seg.page_end {
                        count += 1;
                    } else {
                        break;
                    }
                }
                let _ = install_elf_ro_ws(
                    pages,
                    cache,
                    (seg.seg_start, seg.file_offset, seg.file_end),
                    VirtAddr::from_usize(start),
                    count,
                    seg.flags,
                    &mut pt,
                );
                i += count;
            } else {
                i += 1;
            }
        }
        let mut i = 0;
        while i < rw_ws.len() {
            let start = rw_ws[i].vaddr;
            let Some(seg) = segs.iter().find(|s| {
                s.flags.contains(MappingFlags::WRITE) && start >= s.page_start && start < s.page_end
            }) else {
                i += 1;
                continue;
            };
            // A run may never cross the segment's permission or file bounds.
            let mut count = 1;
            while i + count < rw_ws.len() {
                let next = rw_ws[i + count].vaddr;
                if next >= seg.page_end || next != start + count * PAGE_SIZE_4K {
                    break;
                }
                count += 1;
            }
            install_elf_rw_ws(
                cache,
                (seg.seg_start, seg.file_offset, seg.file_end),
                VirtAddr::from_usize(start),
                count,
                seg.flags,
                &mut pt,
            );
            i += count;
        }
    }

    Ok(elf_parser)
}

fn map_elf_error(err: &'static str) -> AxError {
    debug!("Failed to parse ELF file: {err}");
    AxError::InvalidExecutable
}

#[self_referencing]
struct ElfCacheEntry {
    // Bound retained sources independent of a file's program header count.
    // Later segments use the same constructor without retaining a slot.
    sources: [ElfLoadSource; 4],
    pages: ElfPages,
    ws: SharedElfWorkingSet,
    entry_page: RefCell<[Option<ElfEntryPage>; 4]>,
    cache: CachedFile,
    data: Vec<u8>,
    ldso: Option<String>,
    #[borrows(data)]
    #[covariant]
    elf: ELFHeaders<'this>,
}

impl ElfCacheEntry {
    fn load(loc: Location) -> AxResult<Result<Self, Vec<u8>>> {
        let cache = CachedFile::get_or_create(loc);

        let mut data = vec![0; 4096];
        let read = cache.read_at(&mut data[..], 0)?;
        data.truncate(read);
        let mut entry = match ElfCacheEntry::try_new_or_recover::<AxError>(
            Default::default(),
            Default::default(),
            Default::default(),
            RefCell::new(Default::default()),
            cache.clone(),
            data,
            None,
            |data| {
                let builder = ELFHeadersBuilder::new(data).map_err(map_elf_error)?;
                let range = builder.ph_range();
                if range.end as usize <= data.len() {
                    builder.build(&data[range.start as usize..range.end as usize])
                } else {
                    let mut buf = vec![0; (range.end - range.start) as usize];
                    cache.read_at(&mut buf[..], range.start)?;
                    builder.build(&buf)
                }
                .map_err(map_elf_error)
            },
        ) {
            Ok(e) => e,
            Err((_, heads)) => return Ok(Err(heads.data)),
        };
        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        cache.warm_elf_pages();
        let interp = entry
            .borrow_elf()
            .ph
            .iter()
            .find(|ph| ph.get_type() == Ok(xmas_elf::program::Type::Interp))
            .map(|ph| (ph.offset, ph.file_size as usize));
        if let Some((offset, size)) = interp {
            let head = entry.borrow_data();
            let ldso = if offset as usize <= head.len() && size <= head.len() - offset as usize {
                let slice = &head[offset as usize..offset as usize + size];
                CStr::from_bytes_with_nul(slice)
                    .ok()
                    .and_then(|cstr| cstr.to_str().ok())
                    .map(ToOwned::to_owned)
                    .ok_or(AxError::InvalidInput)?
            } else {
                let mut buf = vec![0; size];
                let n = cache.read_at(&mut buf[..], offset)?;
                assert_eq!(buf.len(), n);
                CStr::from_bytes_with_nul(&buf)
                    .ok()
                    .and_then(|cstr| cstr.to_str().ok())
                    .map(ToOwned::to_owned)
                    .ok_or(AxError::InvalidInput)?
            };
            entry.with_ldso_mut(|slot| *slot = Some(ldso));
        }
        Ok(Ok(entry))
    }
}

struct ElfLoader(LRUCache<ElfCacheEntry, 32>, Option<(String, usize, Location)>);

type LoadResult = Result<(VirtAddr, SmallVec<[AuxEntry; 12]>), Vec<u8>>;

impl ElfLoader {
    const fn new() -> Self {
        Self(LRUCache::new(), None)
    }

    fn load(&mut self, uspace: &mut AddrSpace, loc: &Location) -> AxResult<LoadResult> {
        if !self.0.touch(|e| e.borrow_cache().location().ptr_eq(loc)) {
            match ElfCacheEntry::load(loc.clone())? {
                Ok(e) => {
                    self.0.insert(e);
                }
                Err(data) => {
                    return Ok(Err(data));
                }
            }
        }

        uspace.clear();
        map_trampoline(uspace)?;

        let entry = self.0.front().unwrap();
        let (elf, ldso) = if let Some(ldso) = entry.borrow_ldso().as_ref() {
            let epoch = axfs_ng_vfs::path_epoch();
            // Borrow the interpreter name until the lookup is complete.
            // Only a changed path or epoch needs a new owned cache entry.
            if self.1.as_ref().is_none_or(|(path, stamp, _)| *stamp != epoch || path != ldso) {
                let resolved = FS_CONTEXT.lock().resolve(ldso)?;
                self.1 = Some((ldso.clone(), epoch, resolved));
            }
            let loc = &self.1.as_ref().unwrap().2;
            if !self.0.touch(|e| e.borrow_cache().location().ptr_eq(loc)) {
                let e = ElfCacheEntry::load(loc.clone())?.map_err(|_| AxError::InvalidInput)?;
                self.0.insert(e);
            }

            let mut iter = self.0.iter();
            let ldso = iter.next().unwrap();
            let elf = iter.next().unwrap();
            (elf, Some(ldso))
        } else {
            (entry, None)
        };

        let elf = map_elf(uspace, crate::config::USER_SPACE_BASE, elf, ldso.is_none())?;
        let ldso = ldso
            .map(|elf| map_elf(uspace, crate::config::USER_INTERP_BASE, elf, true))
            .transpose()?;

        let entry = VirtAddr::from_usize(
            ldso.as_ref()
                .map_or_else(|| elf.entry(), |ldso| ldso.entry()),
        );
        let mut auxv = elf
            .aux_vector(PAGE_SIZE_4K, ldso.map(|elf| elf.base()))
            .collect::<SmallVec<[_; 12]>>();
        auxv.extend([
            AuxEntry::new(AuxType::UID, 0),
            AuxEntry::new(AuxType::EUID, 0),
            AuxEntry::new(AuxType::GID, 0),
            AuxEntry::new(AuxType::EGID, 0),
            AuxEntry::new(AuxType::SECURE, 0),
        ]);

        Ok(Ok((entry, auxv)))
    }
}

static ELF_LOADER: Mutex<ElfLoader> = Mutex::new(ElfLoader::new());

/// Clear the ELF cache.
///
/// Useful for removing noises during memory leak detect.
pub fn clear_elf_cache() {
    ELF_LOADER.lock().0.clear();
}

/// Load the user app to the user address space.
///
/// # Arguments
/// - `uspace`: The address space of the user app.
/// - `args`: The arguments of the user app. The first argument is the path of
///   the user app.
/// - `envs`: The environment variables of the user app.
///
/// # Returns
/// - The entry point of the user app.
/// - The stack pointer of the user app.
pub fn load_user_app(
    uspace: &mut AddrSpace,
    path: Option<&str>,
    args: &[String],
    envs: &[String],
) -> AxResult<(VirtAddr, VirtAddr)> {
    let path = path
        .or_else(|| args.first().map(String::as_str))
        .ok_or(AxError::InvalidInput)?;

    let loc = FS_CONTEXT.lock().resolve(path)?;
    load_user_app_at(uspace, path, &loc, args, envs)
}

/// Use the same executable for the ELF lookup and the process metadata.
/// Interpreter paths are resolved separately.
pub(crate) fn load_user_app_at(
    uspace: &mut AddrSpace,
    path: &str,
    loc: &Location,
    args: &[String],
    envs: &[String],
) -> AxResult<(VirtAddr, VirtAddr)> {
    // FIXME: impl `/proc/self/exe` to let busybox retry running
    if path.ends_with(".sh") {
        let new_args: Vec<String> = iter::once("/bin/sh".to_owned())
            .chain(args.iter().cloned())
            .collect();
        return load_user_app(uspace, None, &new_args, envs);
    }

    // Drop the loader guard before a possible recursive shebang load.
    let loaded = ELF_LOADER.lock().load(uspace, loc)?;
    let (entry, auxv) = match loaded {
        Ok((entry, auxv)) => (entry, auxv),
        Err(data) => {
            if data.starts_with(b"#!") {
                let head = &data[2..data.len().min(256)];
                let pos = head.iter().position(|c| *c == b'\n').unwrap_or(head.len());
                let line = core::str::from_utf8(&head[..pos]).map_err(|_| AxError::InvalidInput)?;

                let new_args: Vec<String> = line
                    .trim()
                    .splitn(2, |c: char| c.is_ascii_whitespace())
                    .map(|s| s.trim_ascii().to_owned())
                    .chain(iter::once(path.to_owned()))
                    .chain(args.iter().skip(1).cloned())
                    .collect();
                return load_user_app(uspace, None, &new_args, envs);
            }
            return Err(AxError::InvalidExecutable);
        }
    };

    let ustack_top = VirtAddr::from_usize(crate::config::USER_STACK_TOP);
    let ustack_size = crate::config::USER_STACK_SIZE;
    let stack_data = app_stack_region(args, envs, &auxv, ustack_top.into());
    let user_sp = uspace.map_initial_stack(ustack_top, ustack_size, &stack_data)?;

    let heap_start = VirtAddr::from_usize(crate::config::USER_HEAP_BASE);
    let heap_size = crate::config::USER_HEAP_SIZE;
    uspace.map(
        heap_start,
        heap_size,
        MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER,
        false,
        Backend::new_alloc(heap_start, PageSize::Size4K),
    )?;

    Ok((entry, user_sp))
}
