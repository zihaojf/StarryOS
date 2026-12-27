use alloc::{
    string::{String, ToString},
    sync::Arc,
};

use axfs::FS_CONTEXT;
use axhal::uspace::UserContext;
use axsync::Mutex;
use axtask::{AxTaskExt, spawn_task};
use starry_process::{Pid, Process};

use crate::{
    file::SharedFileTable,
    mm::{copy_from_kernel, load_user_app_at, new_user_aspace_empty},
    pseudofs::{self, dev::tty::N_TTY},
    task::{ProcessData, ProcessMemory, Thread, add_task_to_table, new_user_task, spawn_alarm_task},
};

/// Check both the firmware description and access from supervisor mode.
/// Only a single hart may run while the fast path is enabled.
#[cfg(target_arch = "riscv64")]
fn init_page_zero() {
    let Some(cpu) = axhal::dtb::get_fdt().and_then(|dt| dt.get_node_by_name("cpu@0")) else {
        return;
    };
    let advertised = cpu
        .find_property("riscv,isa-extensions")
        .is_some_and(|prop| prop.str_list().any(|ext| ext == "zicboz"))
        || cpu.find_property("riscv,isa").is_some_and(|prop| {
            prop.str_list().any(|isa| isa.split('_').any(|ext| ext == "zicboz"))
        });
    if !advertised
        || cpu.find_property("riscv,cboz-block-size").and_then(|p| p.u32_list().next()) != Some(64)
    {
        return;
    }

    // The ISA alone does not imply that menvcfg.CBZE permits S-mode use.
    let Ok(mut page) = axalloc::GlobalPage::alloc() else { return };
    page.fill(0xa5);
    // SAFETY: private, page-aligned RAM with a full page of scratch space.
    unsafe { axhal::asm::probe_cbo_zero(page.as_mut_ptr()) };
    let (block, tail) = page.as_slice().split_at(64);
    if block.iter().all(|&b| b == 0) && tail.iter().all(|&b| b == 0xa5) {
        // SAFETY: the only hart executed the instruction and the write
        // covered exactly one 64-byte block.
        unsafe { page_table_multiarch::enable_cbo_zero_64() };
    }
}

/// Initialize and run initproc.
pub fn init(args: &[String], envs: &[String]) {
    crate::profile::init();
    #[cfg(any(target_arch = "loongarch64", target_arch = "riscv64"))]
    if axconfig::plat::MAX_CPU_NUM == 1 {
        // This platform cannot start a second CPU while the local tags are in use.
        unsafe { axhal::asm::enable_local_asids() };
        #[cfg(target_arch = "riscv64")]
        init_page_zero();
        // Coalesce eligible user PTEs in the MTLB; base pages still use the STLB.
        #[cfg(target_arch = "loongarch64")]
        unsafe { axhal::asm::enable_large_refill(axhal::mem::virt_to_phys) };
    }
    pseudofs::mount_all().expect("Failed to mount pseudofs");
    axnet::register_direct_rx(crate::mm::direct_rx_copy);
    // SAFETY: one-time registration before userspace starts. Staging
    // write-protects private 4 KiB frames and holds a reference per entry
    // until release. phys_frame_ptr translates the same kernel linear map.
    unsafe {
        axnet::register_staged_tx(
            crate::mm::stage_tx_pages,
            crate::mm::release_tx_pages,
            crate::mm::phys_frame_ptr,
            crate::mm::matches_staged,
        );
        axnet::register_staged_match_id(crate::mm::matches_staged_id);
    }
    #[cfg(any(target_arch = "loongarch64", target_arch = "riscv64"))]
    axhal::uspace::init_fast_clock(
        axhal::time::ticks_to_nanos(1),
        axhal::time::epochoffset_nanos(),
    );
    spawn_alarm_task();

    let loc = FS_CONTEXT
        .lock()
        .resolve(&args[0])
        .expect("Failed to resolve executable path");
    let path = loc
        .absolute_path()
        .expect("Failed to get executable absolute path");
    let name = loc.name();

    let mut uspace = new_user_aspace_empty()
        .and_then(|mut it| {
            copy_from_kernel(&mut it)?;
            Ok(it)
        })
        .expect("Failed to create user address space");

    let mut merged_envs = envs.to_vec();
    let bootargs = axhal::dtb::get_chosen_bootargs();
    #[cfg(target_arch = "loongarch64")]
    let bootargs = bootargs.or_else(|| {
        if axconfig::PLATFORM != "loongarch64-qemu-virt" {
            return None;
        }
        // QEMU virt direct ELF boot puts -append in the first 512 bytes
        // of the reserved boot_info ROM (hw/loongarch/boot.c:init_boot_rom).
        let ptr = axhal::mem::phys_to_virt(0.into()).as_ptr();
        let bytes = unsafe { core::slice::from_raw_parts(ptr, 512) };
        core::ffi::CStr::from_bytes_until_nul(bytes).ok()?.to_str().ok()
    });
    if let Some(bootargs) = bootargs {
        for token in bootargs.split_whitespace() {
            if let Some(val) = token.strip_prefix("TEST_ONLY=") {
                merged_envs.push(alloc::format!("TEST_ONLY={}", val.replace(',', " ")));
            } else if let Some(val) = token.strip_prefix("TEST_SKIP=") {
                let normalized = if val == "none" {
                    String::new()
                } else {
                    val.replace(',', " ")
                };
                merged_envs.push(alloc::format!("TEST_SKIP={normalized}"));
            } else if token.starts_with("STARRY_PROFILE=") {
                merged_envs.push(token.to_string());
            }
        }
    }

    let (entry_vaddr, ustack_top) = load_user_app_at(&mut uspace, &args[0], &loc, args, &merged_envs)
        .unwrap_or_else(|e| panic!("Failed to load user app: {}", e));

    let uctx = UserContext::new(entry_vaddr.into(), ustack_top, 0);
    let mut task = new_user_task(name, uctx, 0);
    task.ctx_mut().set_page_table_root(uspace.page_table_root());

    let pid = task.id().as_u64() as Pid;
    let proc = Process::new_init(pid);
    proc.add_thread(pid);

    N_TTY.bind_to(&proc).expect("Failed to bind ntty");

    let proc = ProcessData::new(
        proc,
        Arc::new(crate::task::ExecInfo { path: path.to_string(), args: args.to_vec() }),
        ProcessMemory::new(Arc::new(Mutex::new(uspace)), crate::config::USER_HEAP_BASE),
        Arc::default(),
        None,
    );

    let files = SharedFileTable::default();
    crate::file::add_stdio(&mut files.write()).expect("Failed to add stdio");
    let thr = Thread::allocate(pid, proc, files, Default::default(), None);
    *task.task_ext_mut() = Some(AxTaskExt::from_impl(thr));

    let task = spawn_task(task);
    add_task_to_table(&task);

    // TODO: wait for all processes to finish
    let exit_code = task.join();
    info!("Init process exited with code: {exit_code:?}");

    let cx = FS_CONTEXT.lock();
    cx.root_dir()
        .unmount_all()
        .expect("Failed to unmount all filesystems");
    cx.root_dir()
        .filesystem()
        .flush()
        .expect("Failed to flush rootfs");
}
