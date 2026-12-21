use alloc::{string::ToString, sync::Arc, vec::Vec};
use core::ffi::c_char;

use axerrno::{AxError, AxResult};
use axfs::FS_CONTEXT;
use axhal::uspace::UserContext;
use axtask::current;
use starry_vm::vm_load_until_nul;

use crate::{
    config::USER_HEAP_BASE,
    file::current_files,
    mm::{copy_from_kernel, load_user_app_at, new_user_aspace_empty, vm_load_string},
    task::{AsThread, ProcessMemory},
};

pub fn sys_execve(
    uctx: &mut UserContext,
    path: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> AxResult<isize> {
    let path = vm_load_string(path)?;

    let args = if argv.is_null() {
        // Handle NULL argv (treat as empty array)
        Vec::new()
    } else {
        vm_load_until_nul(argv)?
            .into_iter()
            .map(vm_load_string)
            .collect::<Result<Vec<_>, _>>()?
    };

    let envs = if envp.is_null() {
        // Handle NULL envp (treat as empty array)
        Vec::new()
    } else {
        vm_load_until_nul(envp)?
            .into_iter()
            .map(vm_load_string)
            .collect::<Result<Vec<_>, _>>()?
    };

    debug!("sys_execve <= path: {path:?}, args: {args:?}, envs: {envs:?}");

    let curr = current();
    let proc_data = &curr.as_thread().proc_data;

    if proc_data.proc.threads().len() > 1 {
        // TODO: handle multi-thread case
        error!("sys_execve: multi-thread not supported");
        return Err(AxError::WouldBlock);
    }

    let loc = FS_CONTEXT.lock().resolve(&path)?;
    let exe_path = loc.absolute_path()?.to_string();
    // A vfork child must be able to return from a failed exec into the
    // shared image. Never clear a page table that another process uses.
    let shared = curr.as_thread().vfork_active() || Arc::strong_count(&proc_data.memory.read()) > 1;
    let (entry_point, user_stack_base) = if shared {
        let mut space = new_user_aspace_empty()?;
        copy_from_kernel(&mut space)?;
        let entry = load_user_app_at(&mut space, &path, &loc, &args, &envs)?;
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
        let entry = load_user_app_at(&mut memory.aspace.lock(), &path, &loc, &args, &envs)?;
        memory.set_heap_top(USER_HEAP_BASE);
        entry
    };
    curr.set_name(loc.name());

    *proc_data.exe_path.write() = exe_path;
    *proc_data.cmdline.write() = Arc::new(args);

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
