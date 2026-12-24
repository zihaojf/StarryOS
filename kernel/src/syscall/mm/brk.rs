use axerrno::AxResult;
use axhal::paging::MappingFlags;
use axtask::current;
use memory_addr::{VirtAddr, align_up_4k};

use crate::{
    config::{USER_HEAP_BASE, USER_HEAP_SIZE, USER_HEAP_SIZE_MAX},
    task::{AsThread, ProcessMemory},
};

pub fn sys_brk(addr: usize) -> AxResult<isize> {
    let curr = current();
    let memory = curr.as_thread().proc_data.memory();
    Ok(adjust_brk::<false>(&memory, addr).unwrap())
}

pub(crate) fn adjust_brk<const NOWAIT: bool>(memory: &ProcessMemory, addr: usize) -> Option<isize> {
    let old = memory.get_heap_top();
    if addr == old || !(USER_HEAP_BASE..=USER_HEAP_BASE + USER_HEAP_SIZE_MAX).contains(&addr) {
        return Some(old as isize);
    }
    // The loader already mapped the initial heap. Updates inside it do not
    // need a page-table operation or a VMA lock.
    let initial_end = USER_HEAP_BASE + USER_HEAP_SIZE;
    let before = align_up_4k(old).max(initial_end);
    let after = align_up_4k(addr).max(initial_end);
    if before != after {
        let mut space = if NOWAIT { memory.aspace.try_lock()? } else { memory.aspace.lock() };
        let start = VirtAddr::from(before.min(after));
        let size = before.abs_diff(after);
        let result = if after > before {
            space.map_brk::<NOWAIT>(start, size, MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER)
        } else {
            if NOWAIT && !space.simple_anon_edit(start, size, false) { return None; }
            space.unmap(start, size)
        };
        if result.is_err() { return Some(old as isize); }
    }
    memory.set_heap_top(addr);
    Some(addr as isize)
}
