//! [ArceOS] hardware abstraction layer, provides unified APIs for
//! platform-specific operations.
//!
//! It does the bootstrapping and initialization process for the specified
//! platform, and provides useful operations on the hardware.
//!
//! Currently supported platforms (specify by cargo features):
//!
//! - `x86-pc`: Standard PC with x86_64 ISA.
//! - `riscv64-qemu-virt`: QEMU virt machine with RISC-V ISA.
//! - `aarch64-qemu-virt`: QEMU virt machine with AArch64 ISA.
//! - `aarch64-raspi`: Raspberry Pi with AArch64 ISA.
//! - `dummy`: If none of the above platform is selected, the dummy platform
//!   will be used. In this platform, most of the operations are no-op or
//!   `unimplemented!()`. This platform is mainly used for [cargo test].
//!
//! # Cargo Features
//!
//! - `smp`: Enable SMP (symmetric multiprocessing) support.
//! - `fp-simd`: Enable floating-point and SIMD support.
//! - `paging`: Enable page table manipulation.
//! - `irq`: Enable interrupt handling support.
//! - `tls`: Enable kernel space thread-local storage support.
//! - `rtc`: Enable real-time clock support.
//! - `uspace`: Enable user space support.
//!
//! [ArceOS]: https://github.com/arceos-org/arceos
//! [cargo test]: https://doc.rust-lang.org/cargo/guide/tests.html

#![no_std]
#![feature(doc_cfg)]

#[allow(unused_imports)]
#[macro_use]
extern crate log;

#[allow(unused_imports)]
#[macro_use]
extern crate memory_addr;

cfg_if::cfg_if! {
    if #[cfg(feature = "myplat")] {
        // link the custom platform crate in your application.
    }
    else if #[cfg(plat_dyn)] {
        extern crate axplat_dyn;
    }
    else if #[cfg(all(target_os = "none", feature = "defplat"))] {
        #[cfg(target_arch = "x86_64")]
        extern crate axplat_x86_pc;
        #[cfg(target_arch = "aarch64")]
        extern crate axplat_aarch64_qemu_virt;
        #[cfg(target_arch = "riscv64")]
        extern crate axplat_riscv64_qemu_virt;
        #[cfg(target_arch = "loongarch64")]
        extern crate axplat_loongarch64_qemu_virt;
    } else {
        // Link the dummy platform implementation to pass cargo test.
        mod dummy;
    }
}

pub mod dtb;
pub mod mem;
pub mod percpu;
pub mod time;

#[cfg(feature = "tls")]
pub mod tls;

#[cfg(feature = "irq")]
pub mod irq;

#[cfg(feature = "paging")]
pub mod paging;

#[cfg(feature = "profile")]
pub mod profile {
    use core::sync::atomic::{AtomicUsize, Ordering};

    static IRQ_ENTER_HOOK: AtomicUsize = AtomicUsize::new(0);
    static IRQ_EXIT_HOOK: AtomicUsize = AtomicUsize::new(0);
    static IDLE_ENTER_HOOK: AtomicUsize = AtomicUsize::new(0);
    static IDLE_EXIT_HOOK: AtomicUsize = AtomicUsize::new(0);

    pub fn register_mode_hooks(
        irq_enter: fn(),
        irq_exit: fn(),
        idle_enter: fn(),
        idle_exit: fn(),
    ) {
        IRQ_ENTER_HOOK.store(irq_enter as *const () as usize, Ordering::Release);
        IRQ_EXIT_HOOK.store(irq_exit as *const () as usize, Ordering::Release);
        IDLE_ENTER_HOOK.store(idle_enter as *const () as usize, Ordering::Release);
        IDLE_EXIT_HOOK.store(idle_exit as *const () as usize, Ordering::Release);
    }

    #[inline(always)]
    fn call_hook(slot: &AtomicUsize) {
        let addr = slot.load(Ordering::Acquire);
        if addr != 0 {
            let f = unsafe { core::mem::transmute::<usize, fn()>(addr) };
            f();
        }
    }

    #[inline(always)]
    pub fn on_irq_enter() {
        call_hook(&IRQ_ENTER_HOOK);
    }

    #[inline(always)]
    pub fn on_irq_exit() {
        call_hook(&IRQ_EXIT_HOOK);
    }

    #[inline(always)]
    pub fn on_idle_enter() {
        call_hook(&IDLE_ENTER_HOOK);
    }

    #[inline(always)]
    pub fn on_idle_exit() {
        call_hook(&IDLE_EXIT_HOOK);
    }

    /// Number of address-space changes made by the context switch path.
    pub fn ctx_root_changes() -> u64 {
        axcpu::profile::ctx_root_changes()
    }

    /// Single-CPU ASID cache hits and misses.
    pub fn asid_lookups() -> (u64, u64) {
        #[cfg(feature = "paging")]
        { page_table_multiarch::profile::asid_lookups() }
        #[cfg(not(feature = "paging"))]
        { (0, 0) }
    }

    /// LA large refill conflict-cache hits, scans and base fills.
    pub fn la_refills() -> (u64, u64, u64) {
        axcpu::profile::la_refills()
    }

    /// PMD hits, fills and validation failures from the LA refill handler.
    pub use axcpu::profile::la_walk_cache;

    /// Breakdown of failed LA promotion candidates in the refill handler.
    pub fn la_refill_rejects() -> [u64; 4] {
        axcpu::profile::la_refill_rejects()
    }

    pub fn tlb_flush_asid() -> u64 {
        axcpu::profile::tlb_flush_asid()
    }

    #[inline(never)]
    pub fn tlb_flush_all() -> u64 {
        let mut total = axcpu::profile::tlb_flush_all();
        #[cfg(feature = "paging")]
        {
            total += page_table_multiarch::profile::tlb_flush_all();
        }
        total
    }

    pub fn tlb_flush_page() -> u64 {
        let mut total = axcpu::profile::tlb_flush_page();
        #[cfg(feature = "paging")]
        {
            total += page_table_multiarch::profile::tlb_flush_page();
        }
        total
    }

    #[inline(never)]
    pub fn reset_tlb_counters() {
        axcpu::profile::reset();
        #[cfg(feature = "paging")]
        page_table_multiarch::profile::reset();
    }
}

/// Console input and output.
pub mod console {
    #[cfg(feature = "irq")]
    pub use axplat::console::irq_num;
    pub use axplat::console::{read_bytes, write_bytes};
}

/// CPU power management.
pub mod power {
    #[cfg(feature = "smp")]
    pub use axplat::power::cpu_boot;
    pub use axplat::power::system_off;
}

/// Trap handling.
pub mod trap {
    pub use axcpu::trap::{IRQ, PAGE_FAULT, PageFaultFlags, register_trap_handler};
}

/// CPU register states for context switching.
///
/// There are two types of context:
///
/// - [`TaskContext`][axcpu::TaskContext]: The context of a task.
/// - [`TrapFrame`][axcpu::TrapFrame]: The context of an interrupt or an exception.
pub mod context {
    pub use axcpu::{TaskContext, TrapFrame};
}

pub use axcpu::asm;
#[cfg(feature = "uspace")]
pub use axcpu::uspace;
pub use axplat::init::init_later;
#[cfg(feature = "smp")]
pub use axplat::init::{init_early_secondary, init_later_secondary};

/// Initializes the platform and boot argument.
/// This function should be called as early as possible.
pub fn init_early(cpu_id: usize, arg: usize) {
    dtb::init(arg);
    axplat::init::init_early(cpu_id, arg);
}

/// Gets the number of CPUs running in the system.
///
/// When SMP is disabled, this function always returns 1.
///
/// When SMP is enabled, it's the smaller one between the platform-declared CPU
/// number [`axplat::power::cpu_num`] and the configured maximum CPU number
/// `axconfig::plat::MAX_CPU_NUM`.
///
/// This value is determined during the BSP initialization phase.
pub fn cpu_num() -> usize {
    #[cfg(feature = "smp")]
    {
        use spin::Lazy;

        /// The number of CPUs in the system. Based on the number declared by the
        /// platform crate and limited by the configured maximum CPU number.
        static CPU_NUM: Lazy<usize> = Lazy::new(|| {
            let max_cpu_num = axconfig::plat::MAX_CPU_NUM;
            let plat_cpu_num = axplat::power::cpu_num();
            let cpu_num = plat_cpu_num.min(max_cpu_num);

            info!("CPU number: max = {max_cpu_num}, platform = {plat_cpu_num}, use = {cpu_num}");

            if plat_cpu_num > max_cpu_num {
                warn!(
                    "platform declares more CPUs ({plat_cpu_num}) than configured max \
                     ({max_cpu_num}), only the first {max_cpu_num} CPUs will be used."
                );
            }

            cpu_num
        });

        *CPU_NUM
    }
    #[cfg(not(feature = "smp"))]
    {
        1
    }
}

#[allow(unused_macros)]
macro_rules! addr_of_sym {
    ($e:ident) => {
        $e as *const () as usize
    };
}
pub(crate) use addr_of_sym;

/// Prepare a bounded number of free anonymous pages before entering idle.
pub fn prepare_idle_pages() {
    #[cfg(feature = "paging")]
    axalloc::global_allocator().prezero_idle();
}
