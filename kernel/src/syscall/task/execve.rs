use alloc::{string::String, sync::Arc, vec::Vec};
use core::ffi::c_char;

use axerrno::{AxError, AxResult};
use axfs::FS_CONTEXT;
use axhal::uspace::UserContext;
use axtask::current;
use starry_vm::VmPtr;

use crate::{
    config::USER_HEAP_BASE,
    file::current_files,
    mm::{copy_from_kernel, load_user_app_at, new_user_aspace_empty, vm_load_exec_string, with_vm_path},
    task::{AsThread, ProcessMemory},
};

fn load_cstr_array(mut ptr: *const *const c_char) -> AxResult<Vec<String>> {
    if ptr.is_null() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    loop {
        let elem = ptr.vm_read()?;
        if elem.is_null() {
            break;
        }
        out.push(vm_load_exec_string(elem)?);
        ptr = unsafe { ptr.add(1) };
    }
    Ok(out)
}

pub fn sys_execve(
    uctx: &mut UserContext,
    path: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> AxResult<isize> {
    // Finish copying the path before loading argv or replacing the address
    // space. Short paths stay in the existing kernel-side pathname buffer.
    with_vm_path(path, |path| execve_at_path(uctx, path, argv, envp))
}

fn execve_at_path(
    uctx: &mut UserContext,
    path: &str,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> AxResult<isize> {
    let args = load_cstr_array(argv)?;
    let envs = load_cstr_array(envp)?;

    debug!("sys_execve <= path: {path:?}, args: {args:?}, envs: {envs:?}");

    let curr = current();
    let proc_data = &curr.as_thread().proc_data;

    if proc_data.proc.thread_count() > 1 {
        // TODO: handle multi-thread case
        error!("sys_execve: multi-thread not supported");
        return Err(AxError::WouldBlock);
    }

    let loc = FS_CONTEXT.lock().resolve(path)?;
    let exe_path = loc.absolute_path()?.into_string();
    // A vfork child must be able to return from a failed exec into the
    // shared image. Never clear a page table that another process uses.
    let shared = curr.as_thread().vfork_active() || Arc::strong_count(&proc_data.memory.read()) > 1;
    let (entry_point, user_stack_base) = if shared {
        let mut space = new_user_aspace_empty()?;
        copy_from_kernel(&mut space)?;
        let entry = load_user_app_at(&mut space, path, &loc, &args, &envs)?;
        let root = space.page_table_root();
        let fresh = ProcessMemory::new(Arc::new(axsync::Mutex::new(space)), USER_HEAP_BASE);
        let old = {
            let irq = kernel_guard::NoPreemptIrqSave::new();
            let mut memory = proc_data.memory.write();
            // SAFETY: exec is single-threaded, both roots are still live
            // and have the same kernel mapping. Keep the saved root in
            // sync with the hardware through the next context switch.
            unsafe {
                axtask::update_current_context(&irq, |ctx| ctx.set_page_table_root(root));
                axhal::asm::write_user_page_table(root);
            }
            // Tagged root installation already fences a newly assigned
            // ASID. Do not evict the suspended parent's translations.
            #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
            let tagged = axhal::asm::local_asids_enabled();
            #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
            let tagged = false;
            if !tagged { axhal::asm::flush_tlb(None); }
            core::mem::replace(&mut *memory, fresh)
        };
        drop(old);
        entry
    } else {
        let memory = proc_data.memory();
        let entry = load_user_app_at(&mut memory.aspace.lock(), path, &loc, &args, &envs)?;
        memory.set_heap_top(USER_HEAP_BASE);
        entry
    };
    curr.set_name(loc.name());

    let image = Arc::new(crate::task::ExecInfo { path: exe_path, args });
    let old = core::mem::replace(&mut *proc_data.image.write(), image);
    drop(old);

    proc_data.signal.reset_actions_on_exec();

    // Clear set_child_tid after exec since the original address is no longer valid
    curr.as_thread().set_clear_child_tid(0);
    curr.as_thread().set_robust_list_head(0);

    // Close CLOEXEC file descriptors
    curr.as_thread().unshare_files();
    let files = current_files();
    files.write().close_cloexec();

    *uctx = UserContext::new(entry_point.as_usize(), user_stack_base, 0);
    #[cfg(target_arch = "loongarch64")]
    {
        let irq = kernel_guard::NoPreemptIrqSave::new();
        // SAFETY: the running task stays pinned while its saved FP image
        // and the CPU's pending lazy-restore pointer are updated together.
        unsafe {
            axtask::update_current_context(&irq, |ctx| uctx.reset_fp_on_exec(ctx));
        }
    }
    curr.as_thread().complete_vfork();
    Ok(0)
}
