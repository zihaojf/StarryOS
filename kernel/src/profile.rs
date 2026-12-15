//! Lightweight kernel performance profiling ledger (`--features profile`).
//!
//! When the `profile` Cargo feature is disabled, every public item compiles to
//! a zero-sized type or `#[inline(always)]` no-op with zero runtime overhead.

#[cfg(feature = "profile")]
mod imp {
    use alloc::{format, string::String, vec::Vec};
    use core::{
        cell::UnsafeCell,
        sync::atomic::{AtomicU64, Ordering},
    };

    use kernel_guard::IrqSave;
    use syscalls::Sysno;

    use crate::task::Thread;

    pub const MAX_SYSNO: usize = 512;
    const MAX_CPUS: usize = axconfig::plat::MAX_CPU_NUM;
    const STACK_CAP: usize = 16;

    #[repr(usize)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum ExecMode {
        OtherKernel = 0,
        User        = 1,
        Syscall     = 2,
        PageFault   = 3,
        Irq         = 4,
        Idle        = 5,
    }

    struct CpuState {
        initialized: bool,
        last_ts: u64,
        context: ExecutionContext,
    }

    impl CpuState {
        const fn new() -> Self {
            Self {
                initialized: false,
                last_ts: 0,
                context: ExecutionContext::new(),
            }
        }
    }

    struct ExecutionContext {
        stack: [ExecMode; STACK_CAP],
        depth: usize,
        active_sysno: u16,
        syscall_call_ticks: u64,
        epoch: u64,
    }

    impl ExecutionContext {
        const fn new() -> Self {
            Self {
                stack: [ExecMode::OtherKernel; STACK_CAP],
                depth: 1,
                active_sysno: u16::MAX,
                syscall_call_ticks: 0,
                epoch: 0,
            }
        }
    }

    static WINDOW_START: AtomicU64 = AtomicU64::new(0);
    static SYSCALL_ENTRIES: AtomicU64 = AtomicU64::new(0);
    static UNKNOWN_ENTRIES: AtomicU64 = AtomicU64::new(0);
    static EPOCH: AtomicU64 = AtomicU64::new(0);

    struct CpuStateCell(UnsafeCell<CpuState>);
    unsafe impl Sync for CpuStateCell {}

    impl CpuStateCell {
        const fn new() -> Self {
            Self(UnsafeCell::new(CpuState::new()))
        }
    }

    static CPU_STATES: [CpuStateCell; MAX_CPUS] = [const { CpuStateCell::new() }; MAX_CPUS];

    static MODE_TICKS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

    static SYSCALL_COUNT: [AtomicU64; MAX_SYSNO] = [const { AtomicU64::new(0) }; MAX_SYSNO];
    static SYSCALL_TOTAL_TICKS: [AtomicU64; MAX_SYSNO] = [const { AtomicU64::new(0) }; MAX_SYSNO];
    static SYSCALL_COMPLETED_TICKS: [AtomicU64; MAX_SYSNO] =
        [const { AtomicU64::new(0) }; MAX_SYSNO];
    static SYSCALL_MAX_TICKS: [AtomicU64; MAX_SYSNO] = [const { AtomicU64::new(0) }; MAX_SYSNO];

    static PF_COW: AtomicU64 = AtomicU64::new(0);
    static PF_ANON: AtomicU64 = AtomicU64::new(0);
    static THP_SPLIT: AtomicU64 = AtomicU64::new(0);
    static THREAD_REUSED: AtomicU64 = AtomicU64::new(0);
    static MEMORY_IO: AtomicU64 = AtomicU64::new(0);
    static THP_MAP: AtomicU64 = AtomicU64::new(0);
    static ANON_MAX_WRITE_VMA: AtomicU64 = AtomicU64::new(0);
    static ANON_LARGE_WRITES: AtomicU64 = AtomicU64::new(0);
    static PF_FILE: AtomicU64 = AtomicU64::new(0);

    pub struct ThreadProfileState(spin::Mutex<ExecutionContext>);

    impl Default for ThreadProfileState {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ThreadProfileState {
        pub const fn new() -> Self {
            Self(spin::Mutex::new(ExecutionContext::new()))
        }
    }

    #[inline(always)]
    pub fn read_hw_ticks() -> u64 {
        #[cfg(target_arch = "riscv64")]
        {
            let counter: u64;
            unsafe {
                core::arch::asm!("rdtime {}", out(reg) counter, options(nomem, nostack));
            }
            counter
        }
        #[cfg(target_arch = "loongarch64")]
        {
            let counter: u64;
            unsafe {
                core::arch::asm!("rdtime.d {}, {}", out(reg) counter, out(reg) _, options(nomem, nostack));
            }
            counter
        }
        #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
        {
            axhal::time::current_ticks()
        }
    }

    #[inline]
    pub fn timebase_freq_hz() -> u64 {
        let ns_per_m = axhal::time::ticks_to_nanos(1_000_000);
        if ns_per_m > 0 {
            let hz = (1_000_000_000_000_000u128 / ns_per_m as u128) as u64;
            if hz > 0 {
                return hz;
            }
        }
        axconfig::devices::TIMER_FREQUENCY as u64
    }

    #[inline(always)]
    fn cpu_index() -> usize {
        if axconfig::plat::MAX_CPU_NUM > 1 {
            axhal::percpu::this_cpu_id()
        } else {
            0
        }
    }

    #[inline(always)]
    unsafe fn with_cpu_state<R>(f: impl FnOnce(&mut CpuState) -> R) -> R {
        let _irq = IrqSave::new();
        let state = unsafe { &mut *CPU_STATES[cpu_index()].0.get() };
        f(state)
    }

    #[inline(always)]
    fn flush_delta(state: &mut CpuState, now: u64) {
        if !state.initialized {
            state.initialized = true;
            state.last_ts = now;
            return;
        }
        let dt = now.saturating_sub(state.last_ts);
        state.last_ts = now;
        if dt == 0 {
            return;
        }
        let mode = state.context.stack[state.context.depth - 1];
        MODE_TICKS[mode as usize].fetch_add(dt, Ordering::Relaxed);
        if mode == ExecMode::Syscall {
            let sysno = state.context.active_sysno as usize;
            if sysno < MAX_SYSNO {
                SYSCALL_TOTAL_TICKS[sysno].fetch_add(dt, Ordering::Relaxed);
                state.context.syscall_call_ticks =
                    state.context.syscall_call_ticks.saturating_add(dt);
            }
        }
    }

    #[inline(always)]
    fn push_mode(mode: ExecMode) {
        unsafe {
            with_cpu_state(|state| {
                let now = read_hw_ticks();
                flush_delta(state, now);
                if state.context.depth < STACK_CAP {
                    state.context.stack[state.context.depth] = mode;
                    state.context.depth += 1;
                }
            });
        }
    }

    #[inline(always)]
    fn pop_mode(expected: ExecMode) {
        unsafe {
            with_cpu_state(|state| {
                let now = read_hw_ticks();
                flush_delta(state, now);
                if state.context.depth > 1
                    && state.context.stack[state.context.depth - 1] == expected
                {
                    state.context.depth -= 1;
                }
            });
        }
    }

    fn on_irq_enter() {
        push_mode(ExecMode::Irq);
    }

    fn on_irq_exit() {
        pop_mode(ExecMode::Irq);
    }

    fn on_idle_enter() {
        push_mode(ExecMode::Idle);
    }

    fn on_idle_exit() {
        pop_mode(ExecMode::Idle);
    }

    pub fn init() {
        axhal::profile::register_mode_hooks(on_irq_enter, on_irq_exit, on_idle_enter, on_idle_exit);
        unsafe {
            with_cpu_state(|state| {
                state.initialized = true;
                state.last_ts = read_hw_ticks();
                WINDOW_START.store(state.last_ts, Ordering::Relaxed);
            });
        }
    }

    pub struct UserGuard;

    impl UserGuard {
        #[inline(always)]
        pub fn enter() -> Self {
            push_mode(ExecMode::User);
            Self
        }
    }

    impl Drop for UserGuard {
        #[inline(always)]
        fn drop(&mut self) {
            pop_mode(ExecMode::User);
        }
    }

    pub struct PageFaultGuard;

    impl PageFaultGuard {
        #[inline(always)]
        pub fn enter() -> Self {
            push_mode(ExecMode::PageFault);
            Self
        }
    }

    impl Drop for PageFaultGuard {
        #[inline(always)]
        fn drop(&mut self) {
            pop_mode(ExecMode::PageFault);
        }
    }

    #[inline(always)]
    pub fn record_syscall_entry(known: bool) {
        SYSCALL_ENTRIES.fetch_add(1, Ordering::Relaxed);
        if !known {
            UNKNOWN_ENTRIES.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub struct SyscallGuard;

    impl SyscallGuard {
        #[inline(always)]
        pub fn enter(sysno: usize) -> Self {
            unsafe {
                with_cpu_state(|state| {
                    let now = read_hw_ticks();
                    flush_delta(state, now);
                    if state.context.depth < STACK_CAP {
                        state.context.stack[state.context.depth] = ExecMode::Syscall;
                        state.context.depth += 1;
                    }
                    state.context.active_sysno = if sysno < MAX_SYSNO {
                        sysno as u16
                    } else {
                        u16::MAX
                    };
                    state.context.epoch = EPOCH.load(Ordering::Relaxed);
                    state.context.syscall_call_ticks = 0;
                });
            }
            Self
        }
    }

    impl Drop for SyscallGuard {
        #[inline(always)]
        fn drop(&mut self) {
            unsafe {
                with_cpu_state(|state| {
                    let now = read_hw_ticks();
                    flush_delta(state, now);
                    let idx = state.context.active_sysno as usize;
                    let call_ticks = state.context.syscall_call_ticks;
                    if idx < MAX_SYSNO {
                        SYSCALL_COUNT[idx].fetch_add(1, Ordering::Relaxed);
                        SYSCALL_COMPLETED_TICKS[idx].fetch_add(call_ticks, Ordering::Relaxed);
                        SYSCALL_MAX_TICKS[idx].fetch_max(call_ticks, Ordering::Relaxed);
                    }
                    state.context.active_sysno = u16::MAX;
                    state.context.syscall_call_ticks = 0;
                    if state.context.depth > 1
                        && state.context.stack[state.context.depth - 1] == ExecMode::Syscall
                    {
                        state.context.depth -= 1;
                    }
                });
            }
        }
    }

    #[inline(always)]
    pub fn on_task_leave(thr: &Thread) {
        unsafe {
            with_cpu_state(|state| {
                let now = read_hw_ticks();
                flush_delta(state, now);
                *thr.profile.0.lock() =
                    core::mem::replace(&mut state.context, ExecutionContext::new());
            });
        }
    }

    #[inline(always)]
    pub fn on_task_enter(thr: &Thread) {
        unsafe {
            with_cpu_state(|state| {
                let now = read_hw_ticks();
                flush_delta(state, now);
                state.context =
                    core::mem::replace(&mut *thr.profile.0.lock(), ExecutionContext::new());
                // A sleeping call may span a reset between suite measurements.
                if state.context.epoch != EPOCH.load(Ordering::Relaxed) {
                    state.context.syscall_call_ticks = 0;
                    state.context.epoch = EPOCH.load(Ordering::Relaxed);
                }
            });
        }
    }

    // The same populate paths also serve eager mappings. Only successful
    // work performed in a fault handler belongs to the fault counters.
    #[inline(always)]
    fn record_fault(counter: &AtomicU64) {
        unsafe {
            with_cpu_state(|state| {
                if state.context.stack[state.context.depth - 1] == ExecMode::PageFault {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    }

    #[inline(always)]
    pub fn inc_pf_cow() {
        record_fault(&PF_COW);
    }

    #[inline(always)]
    pub fn anon_write_fault(size: usize) {
        ANON_MAX_WRITE_VMA.fetch_max(size as u64, Ordering::Relaxed);
        if size >= axhal::paging::PageSize::Size2M as usize {
            ANON_LARGE_WRITES.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline(always)]
    pub fn thread_reused() { THREAD_REUSED.fetch_add(1, Ordering::Relaxed); }

    #[inline(always)]
    pub fn memory_io() { MEMORY_IO.fetch_add(1, Ordering::Relaxed); }

    #[inline(always)]
    pub fn inc_thp_map() {
        THP_MAP.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn inc_thp_split() {
        THP_SPLIT.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn inc_pf_anon() {
        record_fault(&PF_ANON);
    }

    #[inline(always)]
    pub fn inc_pf_file() {
        record_fault(&PF_FILE);
    }

    pub fn reset() {
        let _irq = IrqSave::new();
        let epoch = EPOCH.fetch_add(1, Ordering::Relaxed) + 1;
        unsafe {
            with_cpu_state(|state| {
                state.initialized = true;
                state.last_ts = read_hw_ticks();
                WINDOW_START.store(state.last_ts, Ordering::Relaxed);
                state.context.epoch = epoch;
                state.context.syscall_call_ticks = 0;
            });
        }
        SYSCALL_ENTRIES.store(0, Ordering::Relaxed);
        UNKNOWN_ENTRIES.store(0, Ordering::Relaxed);
        for slot in &MODE_TICKS {
            slot.store(0, Ordering::Relaxed);
        }
        for i in 0..MAX_SYSNO {
            SYSCALL_COUNT[i].store(0, Ordering::Relaxed);
            SYSCALL_COMPLETED_TICKS[i].store(0, Ordering::Relaxed);
            SYSCALL_TOTAL_TICKS[i].store(0, Ordering::Relaxed);
            SYSCALL_MAX_TICKS[i].store(0, Ordering::Relaxed);
        }
        PF_COW.store(0, Ordering::Relaxed);
        PF_ANON.store(0, Ordering::Relaxed);
        THP_SPLIT.store(0, Ordering::Relaxed);
        THREAD_REUSED.store(0, Ordering::Relaxed);
        MEMORY_IO.store(0, Ordering::Relaxed);
        THP_MAP.store(0, Ordering::Relaxed);
        ANON_MAX_WRITE_VMA.store(0, Ordering::Relaxed);
        ANON_LARGE_WRITES.store(0, Ordering::Relaxed);
        PF_FILE.store(0, Ordering::Relaxed);

        axhal::profile::reset_tlb_counters();
        axalloc::profile::reset();
        axtask::profile::reset();
        axfs::profile::reset();
        axfs_ng_vfs::profile::reset();
    }

    // Decimal values in the profile JSON must be printable while RISC-V FS is Off.
    struct Ratio(u128, u128);

    impl core::fmt::Display for Ratio {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            let digits = f.precision().unwrap_or(3);
            let scale = 10u128.pow(digits as u32);
            let scaled = (self.0 * scale + self.1 / 2).checked_div(self.1).unwrap_or(0);
            write!(f, "{}.{:0digits$}", scaled / scale, scaled % scale)
        }
    }

    fn ticks_to_us(ticks: u64, freq: u64) -> Ratio {
        Ratio(u128::from(ticks) * 1_000_000, freq.into())
    }

    fn ticks_to_ms(ticks: u64, freq: u64) -> Ratio {
        Ratio(u128::from(ticks) * 1_000, freq.into())
    }

    fn arch_name() -> &'static str {
        if cfg!(target_arch = "riscv64") {
            "riscv64"
        } else if cfg!(target_arch = "loongarch64") {
            "loongarch64"
        } else {
            "unknown"
        }
    }

    pub fn dump_json() -> String {
        let mut rows = Vec::with_capacity(MAX_SYSNO);
        let irq = IrqSave::new();
        let window_start = WINDOW_START.load(Ordering::Relaxed);
        let window_end = read_hw_ticks();
        unsafe {
            with_cpu_state(|state| flush_delta(state, window_end));
        }

        let freq = timebase_freq_hz().max(1);
        let entry_count = SYSCALL_ENTRIES.load(Ordering::Relaxed);
        let unknown_entry_count = UNKNOWN_ENTRIES.load(Ordering::Relaxed);

        let other_ticks = MODE_TICKS[ExecMode::OtherKernel as usize].load(Ordering::Relaxed);
        let user_ticks = MODE_TICKS[ExecMode::User as usize].load(Ordering::Relaxed);
        let syscall_ticks = MODE_TICKS[ExecMode::Syscall as usize].load(Ordering::Relaxed);
        let pf_ticks = MODE_TICKS[ExecMode::PageFault as usize].load(Ordering::Relaxed);
        let irq_ticks = MODE_TICKS[ExecMode::Irq as usize].load(Ordering::Relaxed);
        let idle_ticks = MODE_TICKS[ExecMode::Idle as usize].load(Ordering::Relaxed);
        let total_ticks =
            user_ticks + syscall_ticks + pf_ticks + irq_ticks + idle_ticks + other_ticks;

        let pct = |ticks| Ratio(u128::from(ticks) * 100, total_ticks.into());

        struct SyscallRow {
            sysno: usize,
            name: &'static str,
            count: u64,
            completed_ticks: u64,
            total_ticks: u64,
            max_ticks: u64,
        }

        let mut sc_total_count: u64 = 0;
        let mut sc_total_ticks: u64 = 0;
        for sysno in 0..MAX_SYSNO {
            let count = SYSCALL_COUNT[sysno].load(Ordering::Relaxed);
            let total = SYSCALL_TOTAL_TICKS[sysno].load(Ordering::Relaxed);
            let max = SYSCALL_MAX_TICKS[sysno].load(Ordering::Relaxed);
            if count == 0 && total == 0 {
                continue;
            }
            sc_total_count += count;
            sc_total_ticks += total;
            let name = Sysno::new(sysno).map_or("unknown", |s| s.name());
            rows.push(SyscallRow {
                sysno,
                name,
                count,
                completed_ticks: SYSCALL_COMPLETED_TICKS[sysno].load(Ordering::Relaxed),
                total_ticks: total,
                max_ticks: max,
            });
        }

        let [retained_evictions, materialized_file_limit, materialized_byte_limit, materialized_other] =
            axfs::profile::ext4_pressure_counts();
        let (ext4_page_limit, ext4_file_limit) = axfs::profile::ext4_last_mount_limits();
        let pool_overflow_drains = axalloc::profile::pool_overflow_drains();
        let blk_read_ops = axfs::profile::blk_read_ops();
        let blk_read_ticks = axfs::profile::blk_read_ticks();
        let blk_write_ops = axfs::profile::blk_write_ops();
        let blk_write_ticks = axfs::profile::blk_write_ticks();
        let blk_cache_hit = axfs::profile::blk_cache_hit();
        let blk_cache_miss = axfs::profile::blk_cache_miss();
        let page_cache_hit = axfs::profile::page_cache_hit();
        let page_cache_miss = axfs::profile::page_cache_miss();
        let cache_hit = blk_cache_hit + page_cache_hit;
        let cache_miss = blk_cache_miss + page_cache_miss;

        let tlb_flush_all = axhal::profile::tlb_flush_all();
        let tlb_flush_asid = axhal::profile::tlb_flush_asid();
        let tlb_flush_page = axhal::profile::tlb_flush_page();
        let frame_alloc = axalloc::profile::frame_alloc();
        let frame_dealloc = axalloc::profile::frame_dealloc();
        let pf_cow = PF_COW.load(Ordering::Relaxed);
        let pf_anon = PF_ANON.load(Ordering::Relaxed);
        let thp_split = THP_SPLIT.load(Ordering::Relaxed);
        let thread_reused = THREAD_REUSED.load(Ordering::Relaxed);
        let memory_io = MEMORY_IO.load(Ordering::Relaxed);
        let thp_map = THP_MAP.load(Ordering::Relaxed);
        let anon_max_write_vma = ANON_MAX_WRITE_VMA.load(Ordering::Relaxed);
        let anon_large_writes = ANON_LARGE_WRITES.load(Ordering::Relaxed);
        let pf_file = PF_FILE.load(Ordering::Relaxed);

        let vfs_lookup_ops = axfs::profile::vfs_lookup_ops();
        let vfs_lookup_ticks = axfs::profile::vfs_lookup_ticks();
        let dentry_hit = axfs_ng_vfs::profile::dentry_hit();
        let dentry_miss = axfs_ng_vfs::profile::dentry_miss();

        let (task_reused, stack_reused) = axtask::profile::task_reuse();
        let (reap_passes, reap_scanned, reap_requeued) = axtask::profile::reap_stats();
        let (asid_hits, asid_misses) = axhal::profile::asid_lookups();
        let [walk_hits, walk_fills, walk_mismatches] = axhal::profile::la_walk_cache();
        let (la_reuse, la_probe, la_small) = axhal::profile::la_refills();
        let [la_align, la_gap, la_attr, la_sibling] = axhal::profile::la_refill_rejects();
        let ctx_switch_count = axtask::profile::ctx_switch_count();
        let ctx_root_changes = axhal::profile::ctx_root_changes();
        let (pipe_blocks, pipe_reserved, pipe_dispatched) = axtask::profile::pipe_handoffs();
        let task_yield_count = axtask::profile::task_yield_count();

        drop(irq);
        rows.sort_by(|a, b| b.total_ticks.cmp(&a.total_ticks));

        let mut out = String::with_capacity(4096);
        out.push_str("===STARRY_PROFILE_BEGIN===\n{\n");
        out.push_str(&format!(
            "  \"profile_version\": 2,\n  \"arch\": \"{}\",\n  \"timebase_freq_hz\": {},\n  \"accounting_note\": \"Mode \
             ticks are mutually exclusive on-CPU ticks (IRQ, PageFault, and switched-out sleep \
             time excluded from enclosing modes). Syscall count, average and maximum use \
             completed calls within the measurement window.\",\n",
            arch_name(),
            freq
        ));
        if MAX_CPUS == 1 {
            out.push_str(&format!("  \"window_start_ticks\": {window_start}, \"window_end_ticks\": {window_end},\n"));
        }
        out.push_str(&format!(
            "  \"modes\": {{\n\x20   \"total_ticks\": {total_ticks}, \"total_ms\": {:.9},\n\x20   \
             \"user_ticks\": {user_ticks}, \"user_ms\": {:.9}, \"user_pct\": {:.7},\n\x20   \
             \"syscall_ticks\": {syscall_ticks}, \"syscall_ms\": {:.9}, \"syscall_pct\": \
             {:.7},\n\x20   \"page_fault_ticks\": {pf_ticks}, \"page_fault_ms\": {:.9}, \
             \"page_fault_pct\": {:.7},\n\x20   \"irq_ticks\": {irq_ticks}, \"irq_ms\": {:.9}, \
             \"irq_pct\": {:.7},\n\x20   \"idle_ticks\": {idle_ticks}, \"idle_ms\": {:.9}, \
             \"idle_pct\": {:.7},\n\x20   \"other_kernel_ticks\": {other_ticks}, \
             \"other_kernel_ms\": {:.9}, \"other_kernel_pct\": {:.7}\n\x20 }},\n",
            ticks_to_ms(total_ticks, freq),
            ticks_to_ms(user_ticks, freq),
            pct(user_ticks),
            ticks_to_ms(syscall_ticks, freq),
            pct(syscall_ticks),
            ticks_to_ms(pf_ticks, freq),
            pct(pf_ticks),
            ticks_to_ms(irq_ticks, freq),
            pct(irq_ticks),
            ticks_to_ms(idle_ticks, freq),
            pct(idle_ticks),
            ticks_to_ms(other_ticks, freq),
            pct(other_ticks),
        ));

        out.push_str(&format!(
            "  \"syscalls\": {{\n    \"entry_count\": {entry_count}, \"unknown_entry_count\": {unknown_entry_count},\n    \"total_count\": {sc_total_count},\n    \"total_ticks\": \
             {sc_total_ticks},\n    \"total_ms\": {:.9},\n    \"items\": [\n",
            ticks_to_ms(sc_total_ticks, freq),
        ));
        for (idx, row) in rows.iter().enumerate() {
            let avg_us = Ratio(
                u128::from(row.completed_ticks) * 1_000_000,
                u128::from(freq) * u128::from(row.count),
            );
            let sc_pct = Ratio(u128::from(row.total_ticks) * 100, sc_total_ticks.into());
            let comma = if idx + 1 < rows.len() { "," } else { "" };
            out.push_str(&format!(
                "      {{\"sysno\": {}, \"name\": \"{}\", \"count\": {}, \"completed_ticks\": {}, \
                 \"total_ticks\": {}, \"total_ms\": {:.9}, \"avg_us\": {:.9}, \"max_ticks\": {}, \
                 \"max_us\": {:.9}, \"pct\": {:.7}}}{}\n",
                row.sysno,
                row.name,
                row.count,
                row.completed_ticks,
                row.total_ticks,
                ticks_to_ms(row.total_ticks, freq),
                avg_us,
                row.max_ticks,
                ticks_to_us(row.max_ticks, freq),
                sc_pct,
                comma
            ));
        }
        out.push_str("    ]\n  },\n");

        out.push_str(
            &format!(
                "  \"subsystems\": {{\n\x20   \"block\": {{\n\x20     \"blk_read_ops\": \
                 {blk_read_ops}, \"blk_read_ticks\": {blk_read_ticks}, \"blk_read_ms\": \
                 {:.9},\n\x20     \"blk_write_ops\": {blk_write_ops}, \"blk_write_ticks\": \
                 {blk_write_ticks}, \"blk_write_ms\": {:.9},\n\x20     \"cache_hit\": \
                 {cache_hit}, \"cache_miss\": {cache_miss},\n\x20     \"block_cache_hit\": \
                 {blk_cache_hit}, \"block_cache_miss\": {blk_cache_miss},\n\x20     \
                 \"page_cache_hit\": {page_cache_hit}, \"page_cache_miss\": \
                 {page_cache_miss},\n\x20     \"ext4_last_mount_page_limit\": {ext4_page_limit}, \
                 \"ext4_last_mount_file_limit\": {ext4_file_limit}, \
                 \"ext4_retained_lru_evictions\": {retained_evictions}, \
                 \"ext4_materialized_file_limit\": {materialized_file_limit}, \
                 \"ext4_materialized_byte_limit\": {materialized_byte_limit}, \
                 \"ext4_materialized_other\": {materialized_other}\n\x20   }},\n\x20   \"mm\": {{\n\x20     \"tlb_flush_all\": \
                 {tlb_flush_all}, \"tlb_flush_asid\": {tlb_flush_asid}, \"tlb_flush_page\": {tlb_flush_page},\n\x20     \
                 \"pool_overflow_drains\": {pool_overflow_drains}, \"frame_alloc\": {frame_alloc}, \"frame_dealloc\": {frame_dealloc},\n\x20     \
                 \"anon_max_write_vma\": {anon_max_write_vma}, \"anon_large_writes\": {anon_large_writes},\n\x20     \
                 \"memory_io\": {memory_io}, \"task_reused\": {task_reused}, \"stack_reused\": {stack_reused}, \"thread_reused\": {thread_reused},\n\x20     \
                 \"thp_map\": {thp_map}, \"thp_split\": {thp_split}, \"pf_cow\": {pf_cow}, \"pf_anon\": {pf_anon}, \"pf_file\": {pf_file}\n\x20   \
                 }},\n\x20   \"vfs\": {{\n\x20     \"vfs_lookup_ops\": {vfs_lookup_ops}, \
                 \"vfs_lookup_ticks\": {vfs_lookup_ticks}, \"vfs_lookup_ms\": {:.9},\n\x20     \
                 \"dentry_hit\": {dentry_hit}, \"dentry_miss\": {dentry_miss}\n\x20   }},\n\x20   \
                 \"sched\": {{\n\x20     \"ctx_switch_count\": {ctx_switch_count},\n\x20     \
                 \"ctx_root_changes\": {ctx_root_changes}, \"pipe_local_blocks\": {pipe_blocks}, \
                 \"pipe_reader_reserved\": {pipe_reserved}, \"pipe_reader_dispatched\": {pipe_dispatched},\n\x20     \
                 \"reap_passes\": {reap_passes}, \"reap_scanned\": {reap_scanned}, \"reap_requeued\": {reap_requeued},\n\x20     \
                 \"asid_hits\": {asid_hits}, \"asid_misses\": {asid_misses},\n\x20     \
                 \"la_walk_hits\": {walk_hits}, \"la_walk_fills\": {walk_fills}, \"la_walk_mismatches\": {walk_mismatches},\n\x20     \
                 \"la_refill_reuse\": {la_reuse}, \"la_refill_probe\": {la_probe}, \"la_refill_small\": {la_small},\n\x20     \
                 \"la_refill_misaligned\": {la_align}, \"la_refill_frame_gap\": {la_gap},\n\x20     \
                 \"la_refill_attr_mismatch\": {la_attr}, \"la_refill_partial_sibling\": {la_sibling},\n\x20     \
                 \"task_yield_count\": {task_yield_count},\n\x20     \"spinlock_contended\": \
                 null,\n\x20     \"spinlock_note\": \"N/A (lock contention is not instrumented)\"\n\x20   }}\n\x20 }}\n",
                ticks_to_ms(blk_read_ticks, freq),
                ticks_to_ms(blk_write_ticks, freq),
                ticks_to_ms(vfs_lookup_ticks, freq),
            ),
        );
        out.push_str("}\n===STARRY_PROFILE_END===\n");
        out
    }
}

#[cfg(not(feature = "profile"))]
mod imp {
    use crate::task::Thread;

    #[derive(Default)]
    pub struct ThreadProfileState;

    impl ThreadProfileState {
        #[inline(always)]
        pub const fn new() -> Self {
            Self
        }
    }

    #[inline(always)]
    pub fn init() {}

    pub struct UserGuard;
    impl UserGuard {
        #[inline(always)]
        pub fn enter() -> Self {
            Self
        }
    }

    pub struct PageFaultGuard;
    impl PageFaultGuard {
        #[inline(always)]
        pub fn enter() -> Self {
            Self
        }
    }

    #[inline(always)]
    pub fn record_syscall_entry(_known: bool) {}

    pub struct SyscallGuard;
    impl SyscallGuard {
        #[inline(always)]
        pub fn enter(_sysno: usize) -> Self {
            Self
        }
    }

    #[inline(always)]
    pub fn on_task_leave(_thr: &Thread) {}

    #[inline(always)]
    pub fn on_task_enter(_thr: &Thread) {}

    #[inline(always)]
    pub fn inc_pf_cow() {}

    #[inline(always)]
    pub fn thread_reused() {}

    #[inline(always)]
    pub fn memory_io() {}

    #[inline(always)]
    pub fn inc_thp_map() {}

    #[inline(always)]
    pub fn inc_thp_split() {}

    #[inline(always)]
    pub fn inc_pf_anon() {}

    #[inline(always)]
    pub fn inc_pf_file() {}
}

pub use imp::*;
